use std::sync::Arc;

use gpui::{AppContext, Context};

use crate::{RecoveryStage, Route, WorkspaceAction, WorkspaceViewModel};

use super::{SettingsShell, row_actions::CONFIRM_DELETE_LABEL, settings_shell::Confirmed};

impl SettingsShell {
    /// Atomically replaces the workspace projection received from the daemon.
    pub fn apply_workspace_update(
        &mut self,
        workspace: WorkspaceViewModel,
        cx: &mut Context<Self>,
    ) {
        self.model.workspace = workspace;
        cx.notify();
    }

    pub(super) fn emit_workspace_action(
        &mut self,
        action: WorkspaceAction,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            action,
            WorkspaceAction::SearchHistory { .. } | WorkspaceAction::LoadMoreHistory
        ) {
            self.emit_history_action(action, cx);
            return;
        }
        let feedback_route = self.model.active_route;
        if self.workspace_actions.in_flight.is_some() {
            self.report_action_problem(
                feedback_route,
                &action,
                "Another action is still running".to_owned(),
            );
            return;
        }
        let success_feedback = action.success_feedback();
        let newest_before = newest_transcript(&self.model.workspace);
        let sink = Arc::clone(&self.workspace_actions.sink);
        self.routes.pending_destructive_action = None;
        self.routes.history_row_problem = None;
        self.workspace_actions.in_flight = Some(action.clone());
        self.clear_route_feedback_for(feedback_route);
        let task = cx.background_spawn({
            let action = action.clone();
            async move { sink(action) }
        });
        cx.spawn(async move |shell, cx| {
            let result = task.await;
            if let Some(shell) = shell.upgrade() {
                shell.update(cx, |shell, cx| {
                    shell.workspace_actions.in_flight = None;
                    match result {
                        Ok(workspace) => {
                            // A retry copies its text, which History then
                            // lists as its newest transcript.
                            let copied = match &action {
                                WorkspaceAction::CopyTranscript { id } => Some(*id),
                                WorkspaceAction::RetryRecovery { .. } => {
                                    newest_transcript(&workspace).filter(|id| {
                                        newest_before.is_none_or(|before| *id > before)
                                    })
                                }
                                _ => None,
                            };
                            shell.model.workspace = workspace;
                            match success_feedback.filter(|_| copied.is_none()) {
                                Some(message) => {
                                    shell.set_route_feedback_for(feedback_route, message);
                                }
                                None => shell.clear_route_feedback_for(feedback_route),
                            }
                            if let Some(id) = copied {
                                shell.confirm(Confirmed::Copied(id), cx);
                            }
                        }
                        Err(error) => shell.report_action_problem(
                            feedback_route,
                            &action,
                            format!("Could not complete action: {error}"),
                        ),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Says why `action` did not happen: on its own row in History, where a
    /// notice above the list would move that row from under the pointer, and
    /// as the route's feedback anywhere else.
    fn report_action_problem(&mut self, route: Route, action: &WorkspaceAction, message: String) {
        match action.row().filter(|_| route == Route::History) {
            Some(row) => self.routes.history_row_problem = Some((row, message)),
            None => self.set_route_feedback_for(route, message),
        }
    }

    /// History reads have their own latest-wins lane. A slow search must not
    /// block Copy or other workspace mutations, and an
    /// obsolete response must never replace a newer query.
    fn emit_history_action(&mut self, action: WorkspaceAction, cx: &mut Context<Self>) {
        if !self.workspace_actions.history_lane.schedule(&action) {
            return;
        }
        let sink = Arc::clone(&self.workspace_actions.sink);
        self.clear_route_feedback_for(Route::History);
        let task = cx.background_spawn(async move { sink(action) });
        cx.spawn(async move |shell, cx| {
            let result = task.await;
            if let Some(shell) = shell.upgrade() {
                shell.update(cx, |shell, cx| {
                    let completion = shell.workspace_actions.history_lane.complete();
                    if completion.apply_result {
                        match result {
                            Ok(workspace) => {
                                shell.model.workspace.history = workspace.history;
                                shell.clear_route_feedback_for(Route::History);
                            }
                            Err(error) => shell.set_route_feedback_for(
                                Route::History,
                                format!("Could not search history: {error}"),
                            ),
                        }
                    }
                    if let Some(query) = completion.next_search {
                        shell.emit_history_action(WorkspaceAction::SearchHistory { query }, cx);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn submit_history_search(&mut self, query: String, cx: &mut Context<Self>) {
        self.emit_history_action(WorkspaceAction::SearchHistory { query }, cx);
    }

    /// Deletes on the second request for the same `action`. A History row's
    /// button asks for that second click by itself; any other action also
    /// gets the route's guidance.
    pub(super) fn request_destructive_action(
        &mut self,
        action: WorkspaceAction,
        cx: &mut Context<Self>,
    ) {
        if self.routes.pending_destructive_action.as_ref() == Some(&action) {
            self.routes.pending_destructive_action = None;
            self.emit_workspace_action(action, cx);
        } else {
            if action.row().is_none() {
                self.set_route_feedback(format!(
                    "Click {CONFIRM_DELETE_LABEL} to delete it permanently, or continue elsewhere to cancel."
                ));
            }
            self.routes.pending_destructive_action = Some(action);
        }
    }

    /// Stops waiting for the second click on `action`'s delete button.
    pub(super) fn cancel_destructive_action(
        &mut self,
        action: &WorkspaceAction,
        cx: &mut Context<Self>,
    ) {
        if self.routes.pending_destructive_action.as_ref() == Some(action) {
            self.routes.pending_destructive_action = None;
            cx.notify();
        }
    }

    pub(super) fn set_route_feedback(&mut self, message: impl Into<String>) {
        self.set_route_feedback_for(self.model.active_route, message);
    }

    pub(super) fn set_route_feedback_for(&mut self, route: Route, message: impl Into<String>) {
        self.routes.entry_mut(route).feedback = Some(message.into());
    }

    pub(super) fn clear_route_feedback_for(&mut self, route: Route) {
        self.routes.entry_mut(route).feedback = None;
    }

    /// The saved recording whose transcription the daemon is running for
    /// this window, by job id.
    pub(super) fn transcribing_recording(&self) -> Option<&str> {
        match self.workspace_actions.in_flight.as_ref()? {
            WorkspaceAction::RetryRecovery {
                id,
                stage: RecoveryStage::Transcription | RecoveryStage::Cancelled,
            } => Some(id),
            _ => None,
        }
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn route_feedback_for_test(&self, route: Route) -> Option<&str> {
        self.routes.entry(route).feedback.as_deref()
    }
}

/// The highest id among the transcripts History shows. Ids only grow, so a
/// higher one afterwards is a transcript that was just added.
fn newest_transcript(workspace: &WorkspaceViewModel) -> Option<i64> {
    workspace
        .history
        .transcripts
        .iter()
        .map(|transcript| transcript.id)
        .max()
}
