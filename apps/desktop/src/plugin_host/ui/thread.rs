//! Standalone plugin conversations. Only the plugin's editor owns the draft and submit target.

use opencode_plugin_runtime::ui_nodes::rendering;
use rune::{El, TextEdit, Tx, col, row};
use rune_psychoscript::{Data, NodeArgs};
use session_view::{composer, fold::Fold, scroller, style, timeline};

pub(crate) mod files;
pub(crate) mod picker;
use super::{editors, panels};
use crate::App;
use crate::palette::pal;
use crate::plugin_host::{cx, input_changed};

pub(super) fn messages(a: &mut NodeArgs) -> Result<El, String> {
    let p = &pal(a.dark());
    let plugin = rendering().ok_or("ui.thread needs a plugin render")?;
    let scope = format!("{plugin}:{}", a.string("key").unwrap_or("thread"));
    let Some(Data::List(items)) = a.data("messages") else { return Err("ui.thread needs messages".into()) };
    let intrinsic = match a.string("presentation") {
        None | Some("timeline") => false,
        Some("content") => true,
        Some(_) => return Err("Expected thread presentation 'timeline' or 'content'".into()),
    };
    cx::read(cx::Dep::SideWidth);
    cx::with_app(|app| {
        let viewport = a.number("w").map_or_else(|| panels::side_width_for_plugin(app), |w| w as f32);
        let width = if intrinsic { viewport.max(1.0) } else { (viewport - style::sides()).max(1.0).min(style::content_w().max(1.0)) };
        let user = |i| items.get(i).is_some_and(|item: &Data| item.get("role").as_str() == Some("user"));
        let mut rows = col().w_full();
        if !intrinsic { rows = rows.max_w(style::content_w()).py(8.0); }
        for (i, message) in items.iter().enumerate() {
            let id = message.get("id").as_str().ok_or("Missing thread message id")?;
            let id = format!("thread:{}:{scope}:{id}", scope.len());
            let body = message.get("text").as_str().ok_or("Missing thread message text")?;
            let above = i > 0 && user(i - 1);
            let gap = if i == 0 { 0.0 } else if above && user(i) { 4.0 } else { 16.0 };
            let files = files::files(message.get("attachments"));
            let right = user(i) && !intrinsic;
            let media = (!files.is_empty()).then(|| timeline::attachments::inline_files(app, p, &id, files.into(), right));
            let content = match message.get("role").as_str() {
                Some("user" | "assistant") if media.is_some() && body.is_empty() => None,
                Some("user") if !intrinsic => Some(timeline::thread_bubble(app, p, &id, body, timeline::Place {
                    above, below: user(i + 1), top: 0.0, fold: Fold { viewport: width + style::sides(), past: false },
                })),
                Some("user" | "assistant") => {
                    let words = if user(i) {
                        timeline::user_markdown::view(app, p, "", &id, body, false, p.text, width)
                    } else {
                        style::markdown_tinted::<App>(p, body, 0.0, false, p.text, width)
                    };
                    Some(col().w_full().gap(8.0).child(words)
                        .child(row().w_full().child(timeline::tail::thread_copy(app, p, &id, body.to_owned()))))
                }
                _ => return Err("Unexpected thread message role".to_owned()),
            };
            let byline = message.get("byline").as_str().map(|label| {
                let line = row().w_full();
                (if right { line.justify_end() } else { line })
                    .child(rune::text(label.to_owned()).font(style::UI).color(p.muted).truncate())
            });
            rows = rows.child(col().key(id).pt(gap).w_full().gap(8.0).children(byline).children(media).children(content));
        }
        if intrinsic { return Ok(rows); }
        let column = row().w_full().center().px(style::sides() / 2.0).child(rows);
        Ok(scroller::scroller(format!("thread-scroll-{scope}")).stick_bottom()
            .build::<App>(p, col().w_full().grow(1.0).min_h(0.0), column))
    }).ok_or("ui.thread draws only in a render")?
}

pub(super) fn composer(a: &mut NodeArgs, app: &App, edit: &TextEdit, plugin: String, index: usize, in_aux: bool) -> El {
    let p = &pal(a.dark());
    let scope = format!("thread-editor-{plugin}-{index}");
    let disabled = in_aux || a.flag("disabled");
    let items = match a.data("attachments") { Some(Data::List(items)) => items, _ => Vec::new() };
    let pending = files::busy(app, &scope);
    let draft = files::Draft { scope: scope.clone(), items: std::rc::Rc::new(items), change: a.press_later("onAttachmentsChange").filter(|_| !disabled) };
    let live = !disabled && !pending && (!edit.text.trim().is_empty() || !draft.items.is_empty());
    let placeholder = a.string("placeholder").unwrap_or_default().to_owned();
    let mut input = composer::thread_prompt(app, p, edit, placeholder).key(scope.clone()).read_only(disabled);
    let cb = a.press_later("onSubmit");
    let dismiss = a.press_later("onDismiss");
    let handled = std::rc::Rc::new(std::cell::Cell::new(false));
    if dismiss.is_some() { input = input.max_len(8000).min_h(72.0); }
    let submit = {
        let handled = handled.clone();
        let files = draft.items.clone();
        let plugin = plugin.clone();
        move |app: &mut App, tx: &mut Tx| {
            let text = editors::text_in(app, &plugin, index);
            if !disabled && !pending && !tx.key_repeat() && !editors::is_composing(app, &plugin, index)
                && (!text.trim().is_empty() || !files.is_empty())
            {
                handled.set(true);
                crate::plugin_host::submitted(app, &plugin, index, tx);
                if let Some(cb) = &cb {
                    cb.run(app, tx, vec![("text", Data::String(text)), ("attachments", Data::List(files.as_ref().clone()))]);
                }
            }
        }
    };
    if !disabled {
        let send = submit.clone();
        let escape = dismiss.clone();
        let handled = handled.clone();
        let owner = plugin.clone();
        input = input.on_input_key(move |app: &mut App, ev, tx| {
            if editors::is_composing(app, &owner, index) { return false; }
            if ev.key == rune::Key::Enter && (ev.mods.cmd || ev.mods.ctrl) {
                send(app, tx);
                return true;
            }
            if ev.key == rune::Key::Escape && let Some(cb) = &escape {
                handled.set(true);
                cb.run(app, tx, Vec::new());
                return true;
            }
            false
        });
        let owner = plugin.clone();
        let changed = plugin.clone();
        input = input.on_edit(move |app: &mut App| {
            editors::note_side_field(app, &owner);
            editors::get_mut(app, &owner, index)
        }).on_input_change(move |app: &mut App, tx: &mut Tx| input_changed(app, &changed, index, tx))
            .on_submit(submit.clone());
    }
    let docked = a.get("dock").is_none() || a.flag("dock");
    let controls = composer::ThreadControls {
        docked,
        inline: dismiss.is_some(),
        input: draft.clone().paste(input), chips: draft.strip(app, p, &scope), attach: draft.button(p),
        selector: picker::trigger(app, p, a, &scope).filter(|_| !in_aux),
    };
    let card = draft.drops(composer::thread_card(app, p, &scope, controls, live, submit));
    let mut dock = row().w_full().center();
    if docked && dismiss.is_none() { dock = dock.px(style::sides() / 2.0 - style::DOCK_SIDE); }
    if disabled { return dock.child(card); }
    if edit.focused {
        let target = scope.clone();
        let owner = plugin.clone();
        dock = dock.child(rune::el().absolute(0.0, 0.0).key("editor-focus").on_mount(move |app: &mut App, tx| {
            if tx.focused() != Some(&target) {
                editors::note_side_field(app, &owner);
                tx.focus(&target, false);
            }
        }));
    }
    if let Some(cb) = dismiss {
        dock = dock.on_focus_within_change(move |app: &mut App, inside, tx| {
            if !inside && !handled.replace(true) && app.kernel.slots.get(&picker::PICKER).is_none() {
                cb.run(app, tx, Vec::new());
            }
        });
    }
    dock.child(card.preserve_focus_on_press(true).press_on_down().on_press(move |app: &mut App, tx: &mut Tx| {
        editors::note_side_field(app, &plugin);
        let editor = editors::get_mut(app, &plugin, index);
        if !editor.focused {
            let end = editor.text.len();
            editor.set_selection(end, end);
            editor.focused = true;
        }
        tx.focus(&scope, false);
    }))
}
