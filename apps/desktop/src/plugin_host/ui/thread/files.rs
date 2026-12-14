//! Only native user gestures yield file handles. Plugin data always stays inline.

use std::{io::Read, path::Path, rc::Rc};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use opencode_kit::model::Attachment;
use rune::{ClipboardContent, El, FileHandle, Tx, el, row};
use rune_psychoscript::{Data, Press};
use session_view::composer::{self, attachments as media};
use crate::{App, palette::Pal};

const LIMIT: usize = 5 << 20;
const LARGE: &str = "Each file must be at most 5 MiB";

type Batch = Result<Vec<Data>, &'static str>;
pub(crate) struct Pending {
    draft: Draft,
    result: std::sync::mpsc::Receiver<Batch>,
}
pub(crate) static PENDING: opencode_kernel::Slot<Vec<Pending>> = opencode_kernel::Slot::new();

pub(super) fn busy(app: &App, scope: &str) -> bool {
    app.kernel.slots.get(&PENDING).iter().any(|job| job.draft.scope == scope)
}

pub(crate) fn poll(app: &mut App, tx: &mut Tx) -> bool {
    use std::sync::mpsc::TryRecvError;
    if app.kernel.slots.untracked(&PENDING).is_empty() { return false; }
    let mut ready = Vec::new();
    app.kernel.slots.get_mut(&PENDING).retain(|job| {
        let files = match job.result.try_recv() {
            Err(TryRecvError::Empty) => return true,
            Err(TryRecvError::Disconnected) => Err("File input stopped"),
            Ok(result) => result,
        };
        ready.push((job.draft.clone(), files));
        false
    });
    let changed = !ready.is_empty();
    for (draft, result) in ready {
        let mut items = draft.items.as_ref().clone();
        match result {
            Ok(files) => { items.extend(files); draft.emit(app, tx, items, None); }
            Err(error) => draft.emit(app, tx, items, Some(error)),
        }
    }
    changed
}

fn decode(item: &Data) -> Option<Attachment> {
    let name = media::name_of(Path::new(item.get("name").as_str()?));
    let mime = item.get("mime").as_str()?;
    let encoded = item.get("dataUrl").as_str()?.strip_prefix(&format!("data:{mime};base64,"))?;
    if encoded.len() > LIMIT.div_ceil(3) * 4 { return None; }
    let bytes = STANDARD.decode(encoded).ok()?;
    if bytes.len() > LIMIT { return None; }
    Some(Attachment { name, mime: mime.into(), bytes: bytes.into(), media: None })
}

pub(super) fn files(data: &Data) -> Vec<Attachment> {
    if let Data::List(items) = data { items.iter().filter_map(decode).collect() } else { Vec::new() }
}

fn read(file: &FileHandle) -> Result<Data, &'static str> {
    if file.size().is_some_and(|size| size > LIMIT as u64) { return Err(LARGE); }
    if let Some(path) = file.path() && !path.is_file() { return Err("Choose a regular file"); }
    let mut bytes = Vec::new();
    file.reader().and_then(|f| f.take(LIMIT as u64 + 1).read_to_end(&mut bytes)).map_err(|_| "Could not read the selected file")?;
    if bytes.len() > LIMIT { return Err(LARGE); }
    let path = Path::new(file.name());
    let mime = media::mime_for(path, &bytes[..bytes.len().min(4096)]);
    if mime.starts_with("image/") && !media::valid_image_bytes(mime, &bytes) { return Err("Invalid image"); }
    Ok(Data::Map([
        ("id".into(), Data::String(opencode_plugin_runtime::js::random_id())),
        ("name".into(), Data::String(media::name_of(path))),
        ("mime".into(), Data::String(mime.into())),
        ("dataUrl".into(), Data::String(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))),
    ].into()))
}

#[derive(Clone)]
pub(super) struct Draft {
    pub scope: String,
    pub items: Rc<Vec<Data>>,
    pub change: Option<Press>,
}

impl Draft {
    fn emit(&self, app: &mut App, tx: &mut Tx, items: Vec<Data>, error: Option<&str>) {
        if let Some(cb) = &self.change {
            let mut fields = vec![("attachments", Data::List(items))];
            if let Some(e) = error { fields.push(("error", Data::String(e.into()))); }
            cb.run(app, tx, fields);
        }
    }

    fn add(&self, app: &mut App, tx: &mut Tx, files: &[FileHandle]) {
        if files.is_empty() { return; }
        if busy(app, &self.scope) {
            return self.emit(app, tx, self.items.as_ref().clone(), Some("Wait for the current files to finish loading"));
        }
        if self.items.len() + files.len() > 10 {
            return self.emit(app, tx, self.items.as_ref().clone(), Some("Attach up to 10 files"));
        }
        let handles = files.to_vec();
        let (send, result) = std::sync::mpsc::channel();
        let wake = app.plugins.waker.clone();
        if rune::task::spawn("inline-files", move || {
            let _ = send.send(handles.iter().map(read).collect::<Batch>());
            if let Some(wake) = wake { wake(); }
        }).is_err() {
            self.emit(app, tx, self.items.as_ref().clone(), Some("Could not start file input"));
        } else {
            app.kernel.slots.get_mut(&PENDING).push(Pending { draft: self.clone(), result });
        }
    }

    pub fn button(&self, p: &Pal) -> Option<El> {
        self.change.as_ref()?;
        let draft = self.clone();
        Some(composer::attach_button::<App>(p).on_press(move |app: &mut App, tx: &mut Tx| {
            let target = draft.clone();
            tx.pick_files(opencode_feature_composer_input::attachments::pick_attachment_options(app), move |app: &mut App, result, tx| {
                match result {
                    Ok(Some(files)) => target.add(app, tx, &files),
                    Err(_) => target.emit(app, tx, target.items.as_ref().clone(), Some("Could not open the file picker")),
                    _ => {}
                }
            });
        }))
    }

    pub fn strip(&self, app: &App, p: &Pal, scope: &str) -> Option<El> {
        if self.items.is_empty() { return None; }
        let mut strip = row().key("attachments-strip").px(8.0).pt(8.0).pb(4.0).gap(8.0);
        for (i, data) in self.items.iter().enumerate() {
            let Some(file) = decode(data) else { continue };
            let draft = self.clone();
            let remove = self.change.as_ref().map(|_| move |app: &mut App, tx: &mut Tx| {
                if busy(app, &draft.scope) { return; }
                let mut items = draft.items.as_ref().clone();
                items.remove(i);
                draft.emit(app, tx, items, None);
            });
            let id = data.get("id").as_str().unwrap_or_default();
            strip = strip.child(media::thread_chip(app, p, &file, format!("{scope}-file-{id}"), remove));
        }
        Some(el().w_full().key("attachments-scroll").scroll_x().child(strip))
    }

    pub fn drops(self, card: El) -> El {
        if self.change.is_none() { return card; }
        card.on_drop_file_handles(move |app: &mut App, files, tx| self.add(app, tx, files))
    }

    pub fn paste(self, input: El) -> El {
        if self.change.is_none() { return input; }
        input.on_input_paste(move |app: &mut App, content: &ClipboardContent, tx: &mut Tx| {
            if media::is_rich_text_paste(content) { return false; }
            if let Some(image) = content.image() {
                self.add(app, tx, &[FileHandle::from_bytes("image.png", image.png())]);
                return true;
            }
            #[cfg(not(target_arch = "wasm32"))]
            if let Some((format, _, ext)) = media::clipboard_image_format(content.offered_types()) {
                let draft = self.clone();
                tx.read_clipboard_format(format, move |app: &mut App, bytes, tx| {
                    if let Some(bytes) = bytes { draft.add(app, tx, &[FileHandle::from_bytes(format!("image.{ext}"), bytes)]); }
                });
                return true;
            }
            false
        })
    }
}
