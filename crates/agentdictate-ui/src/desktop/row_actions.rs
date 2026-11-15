use gpui::{Context, SharedString, prelude::*, px};
use gpui_component::{
    Sizable,
    button::{Button, ButtonVariants},
};

use crate::{WorkspaceAction, action::action_button};

use super::SettingsShell;

/// A transcript's Copy button. It reads "Copied ✓" while `copied`, and its
/// selector gains a `copied-` prefix so rendered tests can see that state.
pub(super) fn copy_button(id: i64, copied: bool, cx: &mut Context<SettingsShell>) -> Button {
    let action = WorkspaceAction::CopyTranscript { id };
    let selector = action.selector();
    let rendered_selector = if copied {
        format!("copied-{selector}")
    } else {
        selector.clone()
    };
    action_button(SharedString::from(selector))
        .debug_selector(move || rendered_selector)
        .small()
        .label(if copied { "Copied ✓" } else { "Copy" })
        .on_click(cx.listener(move |shell, _, _, cx| {
            shell.emit_workspace_action(action.clone(), cx);
            cx.notify();
        }))
}

/// What a delete button says while it waits for its second click.
pub(super) const CONFIRM_DELETE_LABEL: &str = "Confirm delete";

/// A button that deletes on its second click: the first click relabels it
/// "Confirm delete" and gives its selector a `confirm-` prefix.
pub(super) fn delete_button(
    action: WorkspaceAction,
    label: &'static str,
    pending_destructive_action: Option<&WorkspaceAction>,
    cx: &mut Context<SettingsShell>,
) -> Button {
    let selector = action.selector();
    let pending = pending_destructive_action == Some(&action);
    let rendered_selector = if pending {
        format!("confirm-{selector}")
    } else {
        selector.clone()
    };
    action_button(SharedString::from(rendered_selector.clone()))
        .debug_selector(move || rendered_selector)
        .small()
        .label(if pending { CONFIRM_DELETE_LABEL } else { label })
        .on_click(cx.listener(move |shell, _, _, cx| {
            shell.request_destructive_action(action.clone(), cx);
            cx.notify();
        }))
}

/// Wide enough for "Delete" and "Confirm", so the second click lands where
/// the first did and the buttons beside it stay put.
pub(super) const ROW_DELETE_WIDTH: f32 = 72.0;

/// A History row's Delete. It deletes on its second click: the first turns
/// it into a red "Confirm" of the same width, with a `confirm-` selector
/// prefix, and moving the pointer off it turns it back.
pub(super) fn row_delete_button(
    action: WorkspaceAction,
    pending_destructive_action: Option<&WorkspaceAction>,
    cx: &mut Context<SettingsShell>,
) -> Button {
    let selector = action.selector();
    let pending = pending_destructive_action == Some(&action);
    let rendered_selector = if pending {
        format!("confirm-{selector}")
    } else {
        selector.clone()
    };
    let left_action = action.clone();
    action_button(SharedString::from(selector))
        .debug_selector(move || rendered_selector)
        .small()
        .w(px(ROW_DELETE_WIDTH))
        .label(if pending { "Confirm" } else { "Delete" })
        .when(pending, Button::danger)
        .on_hover(cx.listener(move |shell, hovered: &bool, _, cx| {
            if !hovered {
                shell.cancel_destructive_action(&left_action, cx);
            }
        }))
        .on_click(cx.listener(move |shell, _, _, cx| {
            shell.request_destructive_action(action.clone(), cx);
            cx.notify();
        }))
}
