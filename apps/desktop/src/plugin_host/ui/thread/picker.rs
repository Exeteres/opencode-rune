//! A controlled toolbar choice using the model picker's trigger, layer and option rows.

use std::rc::Rc;
use rune::{El, Key, Span, TextEdit, Tx, rich, text};
use rune_psychoscript::{Data, NodeArgs, Press};
use session_view::{TimelineHost, pickers::{dialog, view}, popover::{self as pop, LIST}, style::UI};
use crate::{App, palette::Pal};

pub(crate) static PICKER: opencode_kernel::Slot<Option<Picker>> = opencode_kernel::Slot::new();
const SEARCH: &str = "thread-picker-search";

struct Choice {
    id: String,
    label: String,
    group: String,
    search: String,
    disabled: bool,
}

struct Options {
    label: String,
    placeholder: String,
    trigger: String,
    value: Option<String>,
    choices: Vec<Choice>,
    select: Press,
}

pub(crate) struct Picker {
    options: Rc<Options>,
    search: TextEdit,
    active: Option<usize>,
}

fn state(app: &mut App) -> &mut Picker {
    app.kernel.slots.get_mut(&PICKER).as_mut().expect("mounted picker")
}

fn close(app: &mut App, tx: &mut Tx) {
    if let Some(picker) = app.kernel.slots.get_mut(&PICKER).take() {
        tx.focus(&picker.options.trigger, true);
        tx.instant();
    }
}

fn choose(app: &mut App, index: usize, tx: &mut Tx) {
    let Some(picker) = app.kernel.slots.get(&PICKER) else { return };
    let opts = picker.options.clone();
    let Some(choice) = opts.choices.get(index).filter(|c| !c.disabled) else { return };
    close(app, tx);
    opts.select.run(app, tx, vec![("value", Data::String(choice.id.clone()))]);
}

pub(super) fn trigger(app: &App, p: &Pal, a: &NodeArgs, scope: &str) -> Option<El> {
    let spec = a.data("selector")?;
    let Data::List(items) = spec.get("options") else { return None };
    let label = spec.get("label").as_str()?;
    let placeholder = spec.get("placeholder").as_str().unwrap_or(label);
    let value = spec.get("value").as_str();
    let choices: Vec<_> = items.iter().filter_map(|item| {
        let label = item.get("label").as_str()?.to_owned();
        let group = item.get("group").as_str().unwrap_or_default().to_owned();
        let meta = item.get("search").as_str().unwrap_or_default();
        Some(Choice { id: item.get("id").as_str()?.to_owned(), search: format!("{label} {group} {meta}").to_lowercase(),
            label, group, disabled: item.get("disabled").as_bool().unwrap_or_default() })
    }).collect();
    let current = choices.iter().find(|c| Some(c.id.as_str()) == value);
    let name = current.map_or(placeholder, |c| c.label.as_str());
    let trigger = format!("{scope}-selector");
    let button = view::toolbar_choice(app, p, &trigger, name).label(format!("{label}: {name}")).help(label.to_owned());
    if spec.get("disabled").as_bool() == Some(true) || a.handler("onSelect").is_none() {
        return Some(button.disabled(true).layer_opacity(0.5));
    }
    let opts = Rc::new(Options { label: label.to_owned(), placeholder: placeholder.to_owned(), trigger,
        value: value.map(str::to_owned), choices, select: a.press_later("onSelect")? });
    Some(button.on_press(move |app: &mut App, tx: &mut Tx| {
        let mut search = TextEdit::default();
        search.focused = true;
        *app.kernel.slots.get_mut(&PICKER) = Some(Picker { options: opts.clone(), search, active: None });
        tx.focus(SEARCH, false);
        tx.instant();
    }))
}

pub(crate) fn layer(app: &App, p: &Pal) -> Option<El> {
    let picker = app.kernel.slots.get(&PICKER).as_ref()?;
    let opts = &picker.options;
    let query = picker.search.text.trim().to_lowercase();
    let visible: Vec<_> = opts.choices.iter().enumerate().filter(|(_, c)| query.split_whitespace().all(|word| c.search.contains(word))).collect();
    let enabled: Vec<_> = visible.iter().filter(|(_, c)| !c.disabled).map(|(i, _)| *i).collect();
    let active = picker.active.filter(|i| enabled.contains(i)).or_else(|| enabled.first().copied());
    let key = |i: usize| format!("thread-option-{i}");
    let field = pop::search_field(p, SEARCH, &picker.search, &opts.placeholder).label(opts.label.clone())
        .active_descendant(active.map(key).unwrap_or_default())
        .on_edit(|app: &mut App| &mut state(app).search)
        .on_input_change(|app: &mut App, tx: &mut Tx| {
            state(app).active = None;
            tx.scroll_to_y("thread-picker-scroll", 0.0);
        })
        .on_input_key(move |app: &mut App, ev, tx| {
            if ev.key == Key::Escape { close(app, tx); return true; }
            let Some(i) = active else { return ev.key == Key::Enter };
            let n = enabled.len();
            let pos = enabled.iter().position(|v| *v == i).unwrap_or(0);
            let next = match ev.key {
                Key::Down => enabled[(pos + 1) % n], Key::Up => enabled[(pos + n - 1) % n],
                Key::Enter => { choose(app, i, tx); return true; }
                _ => return false,
            };
            state(app).active = Some(next);
            tx.scroll_into_view(key(next));
            true
        });
    let mut list = pop::List::new("thread-options", LIST).stuck_headers(p);
    let mut group = "";
    for (i, c) in visible {
        if group != c.group {
            group = &c.group;
            if !group.is_empty() { list.header(p, format!("thread-group-{i}"), group); }
        }
        let name = match dialog::search_match(&c.label, &query) {
            Some(r) => rich(c.label.clone(), vec![Span::new(r.start, r.end).color(p.accent)]),
            None => text(c.label.clone()),
        };
        let words = name.font(UI).color(p.text).shrink().truncate();
        let row = dialog::picker_option(p, &c.label, opts.value.as_ref() == Some(&c.id), words).key(key(i));
        let row = if c.disabled { row.disabled(true).layer_opacity(0.5) } else {
            row.on_pointer_move_local(move |app: &mut App, _, _| state(app).active = Some(i))
                .on_press(move |app: &mut App, tx: &mut Tx| choose(app, i, tx))
        };
        list.option(row, active == Some(i));
    }
    if list.is_empty() {
        list.other(rune::el().w_full().h(120.0).center().child(text("No results").font(UI).color(p.muted)), 120.0);
    }
    list.slide(app.knobs(), p, &query);
    let options = list.build("thread-picker-scroll", f32::MAX).shrink().min_h(0.0);
    let card = dialog::picker_card::<App>(p, &opts.label, field, Vec::new(), options);
    Some(dialog::picker_layer(p, card, close, close))
}
