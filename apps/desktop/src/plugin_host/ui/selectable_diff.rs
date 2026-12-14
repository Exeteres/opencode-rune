//! Unified source rows with a single native selection group. Child indices refer to
//! already built elements so editor identity and callbacks stay with their plugin.

use std::ops::Range;
use std::rc::Rc;
use opencode_code_view::{CodeLook, lang_for_path, visual_columns, expand_tabs_at};
use opencode_plugin_spec::SelectionSource;
use rune::{Color, El, Key, TextSelection, Tx, col, row, text};
use rune_psychoscript::{Data, NodeArgs};
use rustc_hash::{FxHashMap, FxHashSet};
use session_view::scroller;
use crate::{App, palette::pal, plugin_host::cx};

const HEIGHT: f32 = 22.0;

type Edges = std::cell::RefCell<FxHashMap<String, (String, f32)>>;
pub(crate) static EDGES: opencode_kernel::Slot<Edges> = opencode_kernel::Slot::new();

// Rune coalesces selection changes until after input. Remember the gesture across
// view rebuilds and consume it once, so reflow notifications don't inherit it.
type SelectionInput = std::cell::RefCell<Option<(Rc<str>, SelectionSource)>>;
pub(crate) static INPUT: opencode_kernel::Slot<SelectionInput> = opencode_kernel::Slot::new();

// Native scroll anchoring is inactive at scroll zero. Remember the first source
// relative to its viewport so prepending a hunk can retain that edge too.
fn watch_edge(strip: El, view: String, key: String) -> El {
    strip.on_layout_tx(move |_: &mut App, [_, y, _, h], tx| {
        let (view, key) = (view.clone(), key.clone());
        tx.read_layout(view.clone(), move |app: &mut App, rect, tx| {
            let Some([_, top, _, height]) = rect else { return };
            let mut edges = app.kernel.slots.untracked(&EDGES).borrow_mut();
            if edges.len() >= 128 && !edges.contains_key(&view) { edges.clear(); }
            if let Some((previous, center)) = edges.insert(view, (key.clone(), y - top + h / 2.0))
                && previous != key && center >= 0.0 && center < height {
                tx.scroll_key_center_at(previous, center);
            }
        });
        tx.live_only();
    })
}

fn byte(s: &str, offset: usize) -> Option<usize> {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        if units == offset { return Some(i); }
        units += c.len_utf16();
    }
    (units == offset).then_some(s.len())
}

type Sources = FxHashMap<String, (i64, String)>;

fn source_offset(line: &str, at: usize) -> usize {
    let mut extra = 0;
    let mut from = 0;
    for (i, _) in line.match_indices('\t') {
        if at <= i + extra { break; }
        let width = 4 - visual_columns(&line[from..i]) as usize % 4;
        if at < i + extra + width { return i + usize::from((at - i - extra) * 2 >= width); }
        extra += width - 1;
        from = i + 1;
    }
    (at - extra).min(line.len())
}

fn selected(sel: &TextSelection, sources: &Sources) -> Option<(String, Vec<Data>)> {
    let mut body = String::new();
    let mut parts = Vec::new();
    for t in sel.texts().iter().filter(|t| t.is_selected()) {
        let Some((index, line)) = t.key().and_then(|k| sources.get(k)) else { continue };
        let r = t.range();
        let r = source_offset(line, r.start)..source_offset(line, r.end);
        let Some(slice) = line.get(r.clone()) else { continue };
        if slice.is_empty() && !line.is_empty() { continue; }
        let start = line[..r.start].encode_utf16().count() as i64;
        if !parts.is_empty() { body.push('\n'); }
        body.push_str(slice);
        parts.push(Data::Map([
            ("row".into(), Data::Integer(*index)), ("start".into(), Data::Integer(start)),
            ("end".into(), Data::Integer(start + slice.encode_utf16().count() as i64)),
        ].into()));
    }
    (!body.is_empty()).then_some((body, parts))
}

#[derive(Default)]
struct Marks<'a> {
    ranges: FxHashMap<i64, Vec<&'a Data>>,
    groups: FxHashMap<(&'a str, &'a str), (i64, i64)>,
}

impl<'a> Marks<'a> {
    fn new(items: Option<&'a Data>) -> Self {
        let mut out = Self::default();
        if let Some(Data::List(items)) = items {
            for item in items {
                let Some(i) = item.get("row").as_i64() else { continue };
                out.ranges.entry(i).or_default().push(item);
                if let Some(kind @ ("draft" | "selected")) = item.get("kind").as_str() {
                    let group = item.get("group").as_str().unwrap_or_default();
                    let bounds = out.groups.entry((kind, group)).or_insert((i, i));
                    *bounds = (bounds.0.min(i), bounds.1.max(i));
                }
            }
        }
        out
    }

    fn spans(&self, index: i64, line: &str, look: &CodeLook) -> Vec<(Range<usize>, Color)> {
        let mut spans = Vec::new();
        for item in self.ranges.get(&index).into_iter().flatten() {
            let pos = |k| byte(line, usize::try_from(item.get(k).as_i64()?).ok()?);
            let (Some(a), Some(b)) = (pos("start"), pos("end")) else { continue };
            let color = match item.get("kind").as_str() {
                Some("resolved") => look.hover,
                Some("open") => look.match_bg,
                _ => look.selection,
            };
            if a < b { spans.push((a..b, color)); }
        }
        spans
    }
}

fn slot(rows: El, item: &Data, name: &str, children: &mut [Option<El>], width: f32) -> Result<El, String> {
    let Some(index) = item.get(name).as_i64() else { return Ok(rows) };
    let child = children.get_mut(index as usize).and_then(Option::take).ok_or("Missing or reused diff child")?;
    let mut wrap = col().key(format!("{name}-{}", item.get("key").as_str().unwrap_or_default()))
        .w_full().max_w(width).sticky_left(0.0).no_scroll_anchor().selection_group(true);
    if name == "after" { wrap = wrap.pl(8.0).pr(16.0).max_w(width.min(784.0)); }
    Ok(rows.child(wrap.child(child)))
}

pub(super) fn node(a: &mut NodeArgs) -> Result<El, String> {
    let p = pal(a.dark());
    let mut look = CodeLook::new(&p);
    look.mono.size = 12.0;
    let mut children: Vec<_> = std::mem::take(&mut a.children).into_iter().map(Some).collect();
    let Some(Data::List(items)) = a.data("rows") else { return Err("Missing diff rows".into()) };
    let scope = format!("diff-{}-{}", cx::rendering().ok_or("Missing plugin")?, a.string("key").unwrap_or("source"));
    let highlights = a.data("highlights");
    let marks = Marks::new(highlights.as_ref());
    let reveal = a.number("revealRow").map(|v| v as i64).or_else(|| marks.groups.iter()
        .filter(|((kind, _), _)| *kind == "selected").map(|(_, (_, end))| *end).max());
    let mut jump = None;
    let lang = a.string("path").and_then(lang_for_path);
    let mut syntax = vec![Vec::new(); items.len()];
    let mut base = 0;
    for hunk in items.split(|r| r.get("kind").as_str() == Some("hunk")) {
        for excluded in ["add", "delete"] {
            let side: Vec<_> = hunk.iter().enumerate().filter(|(_, r)| {
                let kind = r.get("kind").as_str();
                kind != Some(excluded) && kind != Some("meta")
            }).collect();
            if side.is_empty() { continue; }
            let source = side.iter().map(|(_, r)| r.get("text").as_str().unwrap_or_default()).collect::<Vec<_>>().join("\n");
            let chunk = super::code_node::highlights(&source, lang);
            for (offset, (i, _)) in side.into_iter().enumerate() {
                syntax[base + i] = chunk.line_highlights(offset);
            }
        }
        base += hunk.len() + 1;
    }
    let mut sources = Sources::default();
    let mut ids = FxHashSet::default();
    let mut rows = col().role("list").w_full().selection_group(true).caret_browsing(true);
    let viewport = rune::memo::layout_size(&scope).map_or(784.0, |[w, _]| w);
    let mut first_source = true;
    for (n, item) in items.iter().enumerate() {
        let key = item.get("key").as_str().ok_or("Missing diff row key")?;
        let index = item.get("row").as_i64().ok_or("Missing diff row index")?;
        let line = item.get("text").as_str().ok_or("Missing diff row text")?;
        let id = format!("source-{key}");
        if !ids.insert(index) || sources.insert(id.clone(), (index, line.to_owned())).is_some() {
            return Err("Duplicate diff row key or index".into());
        }
        rows = slot(rows, item, "before", &mut children, viewport)?;
        let (marker, bg) = match item.get("kind").as_str() {
            Some("add") => ("+", look.add.line), Some("delete") => ("-", look.del.line),
            Some("context") => (" ", look.bg), Some("hunk") => ("", look.header_bg),
            Some("meta") => ("", look.bg), _ => return Err("Unknown diff row kind".into()),
        };
        let line_key = format!("{scope}-line-{key}");
        if reveal == Some(index) { jump = Some(line_key.clone()); }
        let mut strip = row().key(line_key.clone()).role("listitem").w_full().h(HEIGHT).center_y().fill(bg);
        if marker.is_empty() {
            strip = strip.pl(12.0).no_scroll_anchor();
        } else {
            if first_source && reveal.is_none() {
                first_source = false;
                strip = watch_edge(strip, scope.clone(), line_key);
            }
            let width = if viewport <= 600.0 { 24.0 } else { 32.0 };
            let mut gutter = row().a11y_hidden().w(width * 2.0 + 8.0).h(HEIGHT).px(4.0).fill(bg).sticky_left(0.0).inert();
            for side in ["oldLine", "newLine"] {
                let number = item.get(side).as_i64().map(|v| v.to_string()).unwrap_or_default();
                gutter = gutter.child(row().w(width).pr(3.0).center_y().justify_end().h(HEIGHT)
                    .child(text(number).font(look.mono_small).color(look.muted)));
            }
            strip = strip.child(gutter).child(text(marker).font(look.mono.lh(HEIGHT)).color(look.muted));
        }
        let mut bgs = marks.spans(index, line, &look);
        let mut shown = line.to_owned();
        if marks.groups.values().any(|&(first,last)| first <= index && index < last) {
            shown.push(' ');
            bgs.push((line.len()..shown.len(), look.selection));
        } else if line.is_empty() { shown.push(' '); }
        let spans = look.spans(shown.len(), &syntax[n], &bgs, None);
        let (shown, spans) = expand_tabs_at(&shown, spans, 4);
        let body = text(shown).key(id).grow(1.0)
            .font(look.mono.lh(HEIGHT)).color(if marker.is_empty() { look.muted } else { look.plain })
            .single_line().selectable(true).selection_color(look.selection).spans(spans);
        strip = strip.child(body);
        rows = slot(rows.child(strip), item, "after", &mut children, viewport)?;
    }
    if let Some(key) = jump {
        let token = a.string("revealKey").unwrap_or_default();
        let view = scope.clone();
        rows = rows.child(rune::el().absolute(0.0, 0.0).key(format!("jump-{key}-{token}"))
            .on_mount(move |_: &mut App, tx| {
                let key = key.clone();
                tx.read_layout(view.clone(), move |_: &mut App, rect, tx| {
                    if let Some([_, _, _, h]) = rect { tx.scroll_key_center_at(key.clone(), h * 0.5); }
                });
            }));
    }
    let sources = Rc::new(sources);
    let copy = sources.clone();
    rows = rows.selection_copy(move |sel| selected(sel, &copy).map(|p| p.0));
    if let Some(cb) = a.press_later("onSelect") {
        let view: Rc<str> = Rc::from(scope.as_str());
        let keys = view.clone();
        let pointer = view.clone();
        rows = rows.on_key_preview(move |app: &mut App, ev, tx| {
            if tx.key_on_focused() {
                let selects = matches!(ev.key, Key::Command('a' | 'A')) || ev.mods.shift && matches!(ev.key,
                    Key::Left | Key::Right | Key::Up | Key::Down | Key::Home | Key::End | Key::PageUp | Key::PageDown);
                app.kernel.slots.untracked(&INPUT).replace(selects.then(|| (keys.clone(), SelectionSource::Keyboard)));
            }
            false
        }).on_any_press(move |app: &mut App, button, at, tx| {
            // A fast press and release can be coalesced without a dragging notification.
            let mut pending = app.kernel.slots.untracked(&INPUT).borrow_mut();
            if button == rune::PointerButton::Primary && (0.0..at.w).contains(&at.x) && (0.0..at.h).contains(&at.y) {
                *pending = Some((pointer.clone(), SelectionSource::Pointer));
            } else if pending.as_ref().is_some_and(|(key, _)| key == &pointer) {
                *pending = None;
            }
            tx.live_only();
        }).on_selection_change(move |app: &mut App, change, tx: &mut Tx| {
            if change.dragging() {
                app.kernel.slots.untracked(&INPUT).replace(Some((view.clone(), SelectionSource::Pointer)));
                return;
            }
            if let Some((body, parts)) = change.selection().and_then(|sel| selected(sel, &sources)) {
                let source = app.kernel.slots.untracked(&INPUT).borrow_mut()
                    .take_if(|(key, _)| key == &view).map_or(SelectionSource::Programmatic, |(_, source)| source);
                cb.run(app, tx, vec![("text", Data::String(body)), ("segments", Data::List(parts)),
                    ("selectionSource", Data::String(source.as_str().to_owned()))]);
            }
        });
    }
    let bar = scroller::native_bar(&p).min_thumb(24.0).row_pitch(HEIGHT);
    Ok(scroller::scroller(scope).bar(scroller::Bar::Styled(bar)).scroll_xy()
        .build::<App>(&p, col().w_full().grow(1.0).min_h(0.0).scroll_anchor(), rows))
}
