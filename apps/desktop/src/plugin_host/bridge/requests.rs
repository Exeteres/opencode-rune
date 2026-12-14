//! Carrying out what plugins asked for ([`super::cx::ask`]) with `&mut App` and the transaction, right
//! after the entry that asked.

mod dispatch;
mod panels;

use std::cell::Cell;

use opencode_plugin_runtime::js::{Data, JsFn};
use rune::Tx;

use super::cx::Request;
use crate::App;
use crate::plugin_host::{FlyoutEvent, Overlay, bump, services};

/// Upper bound on nested re-entrant drain passes for unbounded (`limit == None`) calls so a
/// request ping-pong loop cannot stall the UI thread indefinitely; leftovers wake next frame.
const MAX_UNBOUNDED_ROUNDS: usize = 16;

thread_local! {
    /// Active outer `carry_out_bounded` guard: nested calls (e.g. from `EditorChanged` or
    /// `RunCommand`) return immediately so queued tail items never jump ahead of the active batch
    /// and optimistic `in_flight` sets are never cleared early.
    static DRAINING: Cell<bool> = const { Cell::new(false) };
}

struct DrainGuard;
impl Drop for DrainGuard {
    fn drop(&mut self) {
        DRAINING.set(false);
    }
}

/// Whether an outer `carry_out_bounded` batch is currently executing on this thread.
pub(super) fn is_draining() -> bool {
    DRAINING.get()
}

pub fn carry_out(app: &mut App, tx: &mut Tx) {
    carry_out_bounded(app, tx, None);
}

fn dismisses_message_popup(request: &Request) -> bool {
    matches!(
        request,
        Request::ClosePopover | Request::CopyText(_) | Request::PromptDialog(_)
            | Request::OpenExternal(_) | Request::Reveal(_) | Request::OpenSettings(_)
            | Request::OpenDraft { .. } | Request::NewDraft { .. } | Request::OpenProject { .. }
            | Request::Toast { .. } | Request::OpenDialog { .. } | Request::OpenPopover { .. }
            | Request::OpenIn { .. } | Request::RunCommand { .. } | Request::OpenPanel { .. }
            | Request::TogglePanel { .. } | Request::HidePanel { .. } | Request::OpenLink { .. }
    )
}

/// Drains queued plugin requests in strict FIFO order, optionally capped at `limit` per poll pass.
/// Nested re-entrant calls return immediately; unbounded outer calls drain nested follow-ups up to
/// [`MAX_UNBOUNDED_ROUNDS`]. Whenever any request remains queued on exit, arms
/// `tx.wake_after(Duration::ZERO)` and retains optimistic `in_flight` sets until empty.
pub fn carry_out_bounded(app: &mut App, tx: &mut Tx, limit: Option<usize>) {
    if DRAINING.get() || app.plugins.pending_requests.borrow().is_empty() {
        return;
    }
    DRAINING.set(true);
    let _guard = DrainGuard;
    let max_rounds = if limit.is_some() { 1 } else { MAX_UNBOUNDED_ROUNDS };
    let (mut bump_panels, mut bump_window) = (false, false);
    let mut plugin_bumps: Vec<std::rc::Rc<str>> = Vec::new();
    let push_plugin = |list: &mut Vec<std::rc::Rc<str>>, plugin: &std::rc::Rc<str>| {
        if !list.iter().any(|p| p == plugin) {
            list.push(plugin.clone());
        }
    };
    let overlay_owner = |app: &App| match &app.plugins.overlay {
        Overlay::Popover { plugin, .. } | Overlay::PillMenu { plugin, .. } => Some(plugin.clone()),
        Overlay::Closed => None,
    };
    for _ in 0..max_rounds {
        let asked = {
            let mut q = app.plugins.pending_requests.borrow_mut();
            if q.is_empty() {
                break;
            }
            match limit {
                Some(max) if max > 0 && q.len() > max => q.drain(..max).collect(),
                _ => std::mem::take(&mut *q),
            }
        };
        if asked.iter().any(|(_, r)| dismisses_message_popup(r))
            && app.popup.tag_str().is_some_and(|t| t.starts_with("session.message\0"))
        {
            crate::popup::dismiss(app, tx);
        }
        for (plugin, request) in asked {
            match &request {
                Request::OpenPanel { .. }
                | Request::TogglePanel { .. }
                | Request::SetPanelCompact { .. }
                | Request::ClosePanel { .. }
                | Request::HidePanel { .. }
                | Request::ResizeSide(_) => bump_panels = true,
                #[cfg(not(target_arch = "wasm32"))]
                Request::Embed(_) => bump_panels = true,
                #[cfg(feature = "perf-monitor")]
                Request::PerfControl(_) => {
                    bump_panels = true;
                    bump_window = true;
                }
                Request::Dev { .. } => {
                    bump_panels = true;
                    bump_window = true;
                }
                Request::Redraw | Request::LayoutScroll { .. } | Request::Flyout(_) => {
                    push_plugin(&mut plugin_bumps, &plugin);
                }
                Request::OpenPopover { .. } | Request::ClosePopover => {
                    if let Some(owner) = overlay_owner(app) {
                        push_plugin(&mut plugin_bumps, &owner);
                    }
                    push_plugin(&mut plugin_bumps, &plugin);
                }
                Request::OpenDialog { .. } => {
                    if let Some(owner) = overlay_owner(app) {
                        push_plugin(&mut plugin_bumps, &owner);
                    }
                }
                _ => {}
            }
            dispatch::apply(app, &plugin, request, tx);
        }
    }
    if app.plugins.pending_requests.borrow().is_empty() {
        services::composer_state::clear_in_flight(app);
        services::comments::clear_in_flight(app);
    } else {
        tx.wake_after(std::time::Duration::ZERO);
    }
    if bump_panels {
        crate::plugin_host::bump_scope(crate::plugin_host::SurfaceScope::Panels);
    }
    if bump_window {
        crate::plugin_host::bump_window_slots();
    }
    for plugin in plugin_bumps {
        crate::plugin_host::bump_for_plugin(app, &plugin);
    }
    bump();
}

/// Steps the open popover's flyout (of `plugin`, when named) with `event`.
pub fn step_flyout(app: &mut App, plugin: Option<&std::rc::Rc<str>>, event: FlyoutEvent, tx: &mut Tx) {
    let clock = *app.clock;
    let Overlay::Popover { plugin: owner, flyout, .. } = &mut app.plugins.overlay else { return };
    if plugin.is_some_and(|p| p != owner) {
        return;
    }
    let (next, effect) = std::mem::take(&mut **flyout).step(event);
    **flyout = next;
    if effect.changed {
        // Lists swap at once, as Desktop's do without the submenu motion knob.
        tx.instant();
    }
    if let Some(at) = effect.wake_at {
        tx.wake_after(std::time::Duration::from_secs_f64((at - clock).max(0.0)));
    }
}

/// Pops `"plugin.dialog"` from `OverlayStack` and restores focus to whatever held it before open
/// (yielding to any focus move the close handler itself makes).
fn close_dialog_overlay(app: &mut App, tx: &mut Tx) {
    for effect in app.kernel.step_overlay(opencode_kernel::OverlayEvent::Close("plugin.dialog")) {
        if let opencode_kernel::OverlayEffect::Dismissed { restore_focus: Some(focus), .. } = effect {
            tx.return_focus(focus, tx.focus_visible());
        }
    }
}

fn dialog_handler(app: &App, name: &str) -> Option<(usize, JsFn)> {
    let open = app.plugins.dialog.as_ref()?;
    let (i, p) = app.plugins.running().find(|(_, p)| p.half.id == open.plugin)?;
    let contributions = p.half.contribs.borrow();
    let dialog = contributions.dialogs.iter().find(|c| c.spec.id == open.id)?;
    Some((i, dialog.f(name)?.clone()))
}

pub fn guarded_dialog(app: &App) -> bool {
    dialog_handler(app, "canDismiss").is_some()
}

/// Check the live predicate before changing the dialog, overlay stack or return focus.
/// Explicit Close requests and plugin teardown use their own unconditional paths.
pub fn dismiss_dialog(app: &mut App, tx: &mut Tx) {
    if app.plugins.dialog.is_none() { return; }
    if let Some((i, guard)) = dialog_handler(app, "canDismiss") {
        let Some(script) = app.plugins.list[i].adopted_script() else { return };
        if !matches!(super::cx::enter(app, || script.eval_fn(&guard, &[])), Ok(Data::Bool(true))) {
            return;
        }
    }
    let found = dialog_handler(app, "onDismiss");
    app.plugins.dialog = None;
    tx.instant();
    close_dialog_overlay(app, tx);
    if let Some((i, f)) = found {
        super::commands::spawn(app, i, &f, &[], tx);
    }
}

pub fn close_popover(app: &mut App, tx: &mut Tx) {
    let closed = std::mem::take(&mut app.plugins.overlay);
    if closed.is_open() {
        tx.instant();
        crate::popover::motion::closing(&app.diag.knobs, tx);
    }
    // Focus inside it goes back where it came from (`Tx::return_focus`: a press elsewhere that
    // focused something keeps it).
    if let Overlay::Popover { back: Some(back), .. } = closed {
        tx.return_focus(back, tx.focus_visible());
    }
}
