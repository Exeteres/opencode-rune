//! Frame viewport mount and scroll reports. Host nodes receive function props separately
//! from the standard box prop pass, so a frame must attach its own scroll observer.
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use rune::{El, ScrollSpec, Tx};
use rune_psychoscript::{Data, NodeArgs, Press};

use crate::App;
use crate::plugin_host::cx;

type Position = [f32; 4];

#[derive(Default)]
pub(crate) struct Reports {
    last: HashMap<String, Position>,
    pending: HashMap<String, (Press, Position)>,
}

pub(crate) static REPORTS: opencode_kernel::Slot<Rc<RefCell<Reports>>> = opencode_kernel::Slot::new();

pub(super) fn node(a: &mut NodeArgs) -> Result<El, String> {
    let mut frame = opencode_plugin_runtime::ui_nodes::frame::<App>(a)?;
    let initial = a.number("initialScrollY").filter(|y| y.is_finite());
    if !a.flag("scrollY") { return Ok(frame); }
    let sticky = a.flag("stickBottom");
    frame = if a.flag("scrollX") {
        frame.scroll_xy()
    } else {
        frame.scroll(ScrollSpec { stick_bottom: sticky })
    };
    let observer = a.press_later("onScroll").and_then(|cb| cx::with_app(|app| {
        (cb, app.kernel.slots.untracked(&REPORTS).clone(), app.plugins.waker.clone())
    }));
    // Let a following feed pin its end, but hold a detached reader's visible row
    // when earlier keyed items are inserted or change height.
    if sticky && observer.is_some() { frame = frame.scroll_anchor(); }
    // Keep the mount handler even without an initial value: supplying one later must
    // not count as mounting. Use the resolved path, not a possibly duplicated local key.
    let target = Rc::new(RefCell::new(String::new()));
    let path = target.clone();
    Ok(frame.bind_path(move |name, bind| {
        name.clone_into(&mut path.borrow_mut());
        let Some((cb, reports, wake)) = observer.clone() else { return };
        let name = name.to_owned();
        bind.on_scroll_offset(move |pos| {
            let at = [pos.offset[0], pos.offset[1], pos.max[0], pos.max[1]];
            let mut reports = reports.borrow_mut();
            if reports.last.get(&name) == Some(&at) { return; }
            if reports.last.len() >= 512 { reports.last.clear(); }
            reports.last.insert(name.clone(), at);
            if reports.pending.insert(name.clone(), (cb.clone(), at)).is_none()
                && let Some(wake) = &wake { wake(); }
        });
    }).on_mount(move |app: &mut App, tx| {
        let path = target.borrow();
        if let Some(reports) = app.kernel.slots.try_untracked(&REPORTS) {
            let mut reports = reports.borrow_mut();
            reports.last.remove(&*path);
            reports.pending.remove(&*path);
        }
        // Rune resolves mount requests after layout and before scroll observers and paint.
        if let Some(y) = initial { tx.scroll_to_y_f64(path.clone(), y.max(0.0)); }
        tx.live_only();
    }))
}

pub(crate) fn poll(app: &mut App, tx: &mut Tx) -> bool {
    let Some(reports) = app.kernel.slots.try_untracked(&REPORTS) else { return false };
    let pending = std::mem::take(&mut reports.borrow_mut().pending);
    if pending.is_empty() { return false; }
    for (cb, [x, y, max_x, max_y]) in pending.into_values() {
        let fy = if max_y > 0.0 { (y / max_y).clamp(0.0, 1.0) } else { 0.0 };
        cb.run(app, tx, vec![
            ("kind", Data::String("scroll".into())),
            ("x", Data::Number(x.into())), ("y", Data::Number(y.into())),
            ("maxX", Data::Number(max_x.into())), ("maxY", Data::Number(max_y.into())),
            ("fy", Data::Number(fy.into())),
        ]);
    }
    true
}
