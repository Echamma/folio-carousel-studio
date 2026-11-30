//! Native Folio editor: slides, their copy and pictures, the brand kit, and exports, on the same `.folio.json`
//! files as Electron Folio. Slides are drawn by `render`, the same code exports use.

mod canvas;

use crate::designs;
use crate::model::{CUSTOM_SIZES, FONTS, FORMATS, LAYOUTS, Layer, MAX_LAYERS, PictureEdit, Project, Slide};
use crate::render::{self, Pictures};
use crate::samples;
use crate::storage;
use base64::Engine;
use canopy_ui::{CanopyApp, Host, Job, Place, Receipt, SharedFile, color, font};
use egui::{Color32, Rect, TextureHandle, TextureOptions, Ui, UiBuilder, pos2, vec2};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A UUID-shaped id that differs from every other this program makes. It starts with the fast-changing part of the
/// clock, because project files are named with its first 12 characters (as Electron names them with a random UUID's).
fn new_id() -> String {
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
        ^ count.rotate_left(17);
    let seconds = n / 1_000_000_000;
    format!(
        "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
        n as u32 ^ count as u32,
        (n >> 32) as u16,
        count & 0xfff,
        (seconds >> 12) & 0xfff,
        seconds
    )
}

/// The Figma reference names, in the order of the first nine layouts (Electron's `referenceNames`).
const REFERENCE_NAMES: [&str; 9] = [
    "Introduction",
    "Text Only",
    "Checklist",
    "Quote",
    "Image Center",
    "Image Left",
    "Image Right",
    "Image Compare",
    "Thank You",
];

/// Electron Folio's bundled Figma references: `assets\references` next to the exe or above it, or in this checkout.
fn references_folder() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok();
    let beside = exe
        .iter()
        .flat_map(|exe| exe.ancestors().skip(1).take(6))
        .map(|dir| dir.join("assets").join("references"));
    let checkout = std::iter::once(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("assets")
            .join("references"),
    );
    beside.chain(checkout).find(|dir| dir.is_dir())
}

/// A reference drawn about 260 px tall: SVGs through resvg, pictures through `image`.
fn reference_picture(path: &Path) -> Option<egui::ColorImage> {
    let image = if path.extension().is_some_and(|e| e == "svg") {
        let tree = resvg::usvg::Tree::from_data(
            &std::fs::read(path).ok()?,
            &resvg::usvg::Options::default(),
        )
        .ok()?;
        let size = tree.size();
        let scale = 260.0 / size.height();
        let mut pixmap = tiny_skia::Pixmap::new((size.width() * scale).ceil() as u32, 260)?;
        resvg::render(
            &tree,
            tiny_skia::Transform::from_scale(scale, scale),
            &mut pixmap.as_mut(),
        );
        image::RgbaImage::from_raw(pixmap.width(), pixmap.height(), pixmap.take())?
    } else {
        let picture = image::open(path).ok()?;
        picture.thumbnail(1000, 260).to_rgba8()
    };
    Some(egui::ColorImage::from_rgba_premultiplied(
        [image.width() as usize, image.height() as usize],
        image.as_raw(),
    ))
}

/// An app's name from its Canopy id, for messages.
fn app_name(id: &str) -> String {
    match id {
        "streamcuts" => "StreamCuts".into(),
        other => {
            let mut chars = other.chars();
            chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
        }
    }
}

/// Another app asking Folio to edit a picture: the document id `edit-picture:` followed by this as JSON, opened with
/// `Host::open_in("folio", ...)`. Folio opens the picture at its own size (or the project it made from it last time);
/// Save writes the edited picture as a PNG into the exports folder and opens `edited-picture:` + [`EditedPicture`]
/// as JSON in `app`, with `reply` given back as it came.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct PictureRequest {
    pub path: String,
    pub app: String,
    #[serde(default)]
    pub reply: String,
}

pub const EDIT_PICTURE: &str = "edit-picture:";
pub const EDITED_PICTURE: &str = "edited-picture:";

/// What Folio hands back after Save.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct EditedPicture {
    pub path: String,
    pub reply: String,
}

/// The New menu's own designs: one empty slide in `format`, with no background at all if `transparent`.
fn new_design(format: &str, transparent: bool) -> Project {
    let mut project = Project {
        name: if transparent { "Untitled transparent design" } else { "Untitled design" }.into(),
        format: format.into(),
        ..Project::starter(&mut new_id)
    };
    let mut slide = designs::slide("empty", &project, &mut new_id);
    slide.transparent = transparent;
    project.slides = vec![slide];
    project
}

/// A picture file as the data URL Folio projects embed (PNG, JPEG or WebP under 15 MB, as in Electron).
fn picture_url(path: &Path) -> Result<String, String> {
    let mime = match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => return Err("Use PNG, JPEG or WebP pictures".into()),
    };
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    if bytes.len() > 15 * 1024 * 1024 {
        return Err("Use photos under 15 MB".into());
    }
    Ok(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

pub struct Folio {
    place: Place,
    project: Project,
    selected: usize,
    pictures: Pictures,
    /// The selected slide as drawn, and what it was drawn from.
    preview: Option<(TextureHandle, Project, usize)>,
    reduced: bool,
    /// Last drawn slide rectangle in window coordinates, for file drop placement.
    slide_rect: Option<Rect>,
    undo: Vec<Project>,
    redo: Vec<Project>,
    edited_at: Option<Instant>,
    /// Saving didn't work last time, which has been said.
    unsaved: bool,
    show_projects: bool,
    /// What to say, and what went wrong (which stays up).
    notice: Option<String>,
    errors: Vec<String>,
    /// The elements picked on the slide (by id), the drag in progress, and the guides it is snapping to.
    picked: Vec<String>,
    drag: Option<canvas::Drag>,
    guides: Vec<canvas::Guide>,
    /// Elements copied with Ctrl+C, and whether the text box of the picked one should take the keyboard.
    clipboard: Vec<Layer>,
    focus_text: bool,
    /// The slide list's pictures: each with the slide and the look it was drawn from.
    thumbs: Vec<Option<(Slide, String, TextureHandle)>>,
    /// The project gallery's search, and project covers by file name (with the time they were saved).
    search: String,
    covers: std::collections::HashMap<String, (u64, TextureHandle)>,
    /// The layout picker, and its thumbnails with the brand they were drawn in (accent, theme, font).
    show_layouts: bool,
    layout_thumbs: Option<((String, String, String), Vec<TextureHandle>)>,
    /// The preview dialog's slide, and its picture (with what it was drawn from).
    preview_index: Option<usize>,
    preview_big: Option<(TextureHandle, Project, usize)>,
    /// The Figma reference library: open, the size and theme shown, and pictures read so far by file name.
    show_references: bool,
    reference_look: (String, String),
    reference_pictures: std::collections::HashMap<String, Option<TextureHandle>>,
    /// The picture files exports are written as, and the exports being drawn.
    export_as: render::Picture,
    exports: Vec<Exporting>,
}

/// An export being drawn in the background.
struct Exporting {
    id: String,
    name: String,
    /// How many slides it has, and how many are drawn.
    slides: usize,
    drawn: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    started: Instant,
    result: Receiver<Result<PathBuf, String>>,
}

/// Draws some slides and writes them into `folder`: one as a picture, more as a ZIP of them. Counts them in `drawn`;
/// nothing's written when it's stopped.
fn draw(project: &Project, slides: &[usize], kind: render::Picture, folder: &Path, drawn: &AtomicUsize, stop: &AtomicBool) -> Result<PathBuf, String> {
    let (name, ext) = (storage::safe_name(&project.name), kind.extension());
    let mut pictures = Pictures::default();
    let mut files = Vec::new();
    for &slide in slides {
        files.push(render::encode(project, slide, &mut pictures, kind)?);
        drawn.fetch_add(1, Ordering::Relaxed);
        if stop.load(Ordering::Relaxed) {
            return Err("Stopped.".into());
        }
    }
    let (file, bytes) = match files.as_mut_slice() {
        [one] => (format!("{name}.{ext}"), std::mem::take(one)),
        files => {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            for (i, bytes) in files.iter().enumerate() {
                zip.start_file(format!("{:02}-{name}.{ext}", i + 1), zip::write::SimpleFileOptions::default()).map_err(|e| e.to_string())?;
                std::io::Write::write_all(&mut zip, bytes).map_err(|e| e.to_string())?;
            }
            (format!("{name}.zip"), zip.finish().map_err(|e| e.to_string())?.into_inner())
        }
    };
    let written = canopy_ui::canopy_core::files::write_into(folder, &file, &bytes).map_err(|e| e.0)?;
    Ok(folder.join(written))
}

impl Folio {
    pub fn new(place: Place) -> Self {
        // A standalone Folio adds the Fun Tech carousels to its folder the first time, as Electron does.
        samples::seed(&place);
        let documents = storage::list(&place);
        let latest = documents.iter().max_by_key(|d| d.saved_at);
        let project = storage::load_recovery(&place, latest.map_or(0, |d| d.saved_at))
            .or_else(|| latest.and_then(|doc| storage::load_document(&place, &doc.id).ok()))
            .unwrap_or_else(|| Project::starter(&mut new_id));
        Self {
            place,
            project,
            selected: 0,
            pictures: Pictures::default(),
            preview: None,
            reduced: false,
            slide_rect: None,
            undo: Vec::new(),
            redo: Vec::new(),
            edited_at: None,
            unsaved: false,
            show_projects: false,
            notice: None,
            errors: Vec::new(),
            picked: Vec::new(),
            drag: None,
            guides: Vec::new(),
            clipboard: Vec::new(),
            focus_text: false,
            thumbs: Vec::new(),
            search: String::new(),
            covers: Default::default(),
            show_layouts: false,
            layout_thumbs: None,
            preview_index: None,
            preview_big: None,
            show_references: false,
            reference_look: (String::new(), String::new()),
            reference_pictures: Default::default(),
            export_as: render::Picture::default(),
            exports: Vec::new(),
        }
    }

    fn open(&mut self, project: Project) -> Result<(), String> {
        self.save()
            .map_err(|error| format!("Couldn't save the current project: {error}"))?;
        (self.project, self.selected, self.preview) = (project, 0, None);
        self.picked.clear();
        self.thumbs.clear();
        self.undo.clear();
        self.redo.clear();
        Ok(())
    }

    /// Opens a picture another app sent: the project made from it before (matched by the picture or the edited
    /// copy Save wrote), else a new one at the picture's own size with the picture as an element on a transparent
    /// slide, so its own transparency survives.
    fn edit_picture(&mut self, request: PictureRequest) -> Result<(), String> {
        let same = |p: &str| Path::new(p) == Path::new(&request.path);
        let matches = |project: &Project| {
            project.picture_edit.as_ref().is_some_and(|e| e.app == request.app && (same(&e.source) || e.output.as_deref().is_some_and(same)))
        };
        let reply = |project: &mut Project| {
            if let Some(edit) = &mut project.picture_edit {
                edit.reply = request.reply.clone();
            }
        };
        if matches(&self.project) {
            reply(&mut self.project);
            return Ok(());
        }
        let mut documents = storage::list(&self.place);
        documents.sort_by_key(|d| std::cmp::Reverse(d.saved_at));
        if let Some(mut earlier) = documents.iter().filter_map(|d| storage::load_document(&self.place, &d.id).ok()).find(|p| matches(p)) {
            reply(&mut earlier);
            self.open(earlier)?;
            self.edited_at = Some(Instant::now());
            return Ok(());
        }
        let path = Path::new(&request.path);
        let url = picture_url(path)?;
        let (w, h) = image::image_dimensions(path).map_err(|e| e.to_string())?;
        if !CUSTOM_SIZES.contains(&w) || !CUSTOM_SIZES.contains(&h) {
            return Err(format!("Folio edits pictures from {} to {} pixels a side; this one is {w} x {h}", CUSTOM_SIZES.start(), CUSTOM_SIZES.end()));
        }
        let name: String = path.file_stem().map_or_else(|| "Picture".into(), |s| s.to_string_lossy().into_owned()).chars().take(90).collect();
        let mut project = Project {
            name: name.clone(),
            format: "custom".into(),
            custom_size: Some([w, h]),
            picture_edit: Some(PictureEdit { source: request.path.clone(), output: None, app: request.app.clone(), reply: request.reply.clone() }),
            ..Project::starter(&mut new_id)
        };
        let mut slide = Slide { eyebrow: String::new(), title: name, body: String::new(), texture: false, swipe: false, transparent: true, ..Slide::new("blank", new_id()) };
        slide.layers.push(Layer { id: new_id(), kind: "image".into(), x: 0.0, y: 0.0, width: w as f32, height: h as f32, src: Some(url), ..Layer::default() });
        project.slides = vec![slide];
        project.validate()?;
        self.open(project)?;
        self.edited_at = Some(Instant::now());
        Ok(())
    }

    /// After Save, for a picture another app sent: the first slide written as a PNG (the same file each time, in
    /// the exports folder) and handed back. What to tell the person, or nothing for an ordinary project.
    fn give_back(&mut self, host: &mut dyn Host) -> Result<Option<String>, String> {
        let Some(edit) = self.project.picture_edit.clone() else {
            return Ok(None);
        };
        let output = match edit.output.clone() {
            Some(output) => std::path::PathBuf::from(output),
            None => {
                std::fs::create_dir_all(&self.place.exports_dir).map_err(|e| e.to_string())?;
                let stem = storage::safe_name(&self.project.name);
                let output = self.place.exports_dir.join(canopy_ui::canopy_core::files::unique_name(&self.place.exports_dir, &format!("{stem} (edited).png")));
                if let Some(link) = &mut self.project.picture_edit {
                    link.output = Some(output.to_string_lossy().into_owned());
                }
                // Remember the file, so the next Save writes the same one.
                self.save()?;
                output
            }
        };
        let png = render::png(&self.project, 0, &mut self.pictures)?;
        canopy_ui::canopy_core::files::write_atomic(&output, &png).map_err(|e| e.to_string())?;
        let file = output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let back = EditedPicture { path: output.to_string_lossy().into_owned(), reply: edit.reply };
        let document = format!("{EDITED_PICTURE}{}", serde_json::to_string(&back).map_err(|e| e.to_string())?);
        Ok(Some(if host.open_in(&edit.app, &document) {
            format!("Saved {file} and sent it back to {}", app_name(&edit.app))
        } else {
            format!("Saved {file}; open {} in Canopy to take it back", app_name(&edit.app))
        }))
    }

    fn receive_files(
        &mut self,
        files: Vec<SharedFile>,
        at: Option<(f32, f32)>,
        host: &mut dyn Host,
    ) -> Receipt {
        let mut receipt = Receipt::default();
        for file in files {
            let name = file.name.to_lowercase();
            let taken = if name.ends_with(".folio.json") {
                storage::load(&file.path).and_then(|mut project| {
                    project.extra.remove("folderFileName");
                    for slide in &mut project.slides {
                        slide.id = new_id();
                    }
                    self.open(project)?;
                    self.edited_at = Some(Instant::now());
                    Ok(())
                })
            } else {
                let before = self.project.clone();
                let result = picture_url(&file.path).and_then(|url| {
                    let (w, h) = image::image_dimensions(&file.path).map_err(|e| e.to_string())?;
                    self.add_image_data(url, w, h, at)
                });
                if result.is_ok() {
                    self.undo.push(before);
                    if self.undo.len() > 100 {
                        self.undo.remove(0);
                    }
                    self.redo.clear();
                    self.edited_at = Some(Instant::now());
                }
                result
            };
            match taken {
                Ok(()) => receipt.accepted += 1,
                Err(error) => {
                    host.error(format!("{}: {error}", file.name));
                    receipt.skipped.push(file.name);
                }
            }
        }
        if receipt.accepted > 0 {
            host.toast(format!("Folio took {} file(s)", receipt.accepted));
        }
        receipt
    }

    fn slide(&mut self) -> &mut Slide {
        let index = self.selected.min(self.project.slides.len() - 1);
        &mut self.project.slides[index]
    }

    fn toolbar(&mut self, ui: &mut Ui, host: &mut dyn Host) {
        ui.horizontal(|ui| {
            if ui.button("Projects").clicked() {
                self.show_projects = true;
            }
            ui.menu_button("New", |ui| {
                let start = if ui
                    .button("Starter carousel")
                    .on_hover_text("The art of a good carousel: five layouts to rewrite")
                    .clicked()
                {
                    Some(Project::starter(&mut new_id))
                } else if ui
                    .button("Navy ribbon carousel")
                    .on_hover_text("Eight square slides with torn white ribbons")
                    .clicked()
                {
                    Some(samples::navy(&mut new_id))
                } else {
                    // A design of your own: one empty slide, in the size you pick.
                    ui.separator();
                    FORMATS
                        .into_iter()
                        .find(|(_, name, w, h)| ui.button(format!("Blank {} ({w} × {h})", name.to_lowercase())).clicked())
                        .map(|(format, ..)| (format, false))
                        .or_else(|| {
                            // A see-through vertical canvas, for overlays and stickers.
                            ui.button("Transparent story (1080 × 1920)")
                                .on_hover_text("A blank 1080 × 1920 slide with no background: PNG and WebP exports stay see-through")
                                .clicked()
                                .then_some(("story", true))
                        })
                        .map(|(format, transparent)| new_design(format, transparent))
                };
                if let Some(project) = start {
                    match self.open(project) {
                        Ok(()) => self.edited_at = Some(Instant::now()),
                        Err(error) => self.errors.push(error),
                    }
                    ui.close();
                }
            });
            if ui
                .add_enabled(!self.undo.is_empty(), egui::Button::new("Undo"))
                .clicked()
            {
                if let Some(previous) = self.undo.pop() {
                    self.redo
                        .push(std::mem::replace(&mut self.project, previous));
                }
            }
            if ui
                .add_enabled(!self.redo.is_empty(), egui::Button::new("Redo"))
                .clicked()
            {
                if let Some(next) = self.redo.pop() {
                    self.undo.push(std::mem::replace(&mut self.project, next));
                }
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.project.name)
                    .desired_width(220.0)
                    .font(font::bold(14.0)),
            );
            let back = self.project.picture_edit.as_ref().map(|edit| app_name(&edit.app));
            let save = ui.button("Save");
            let save = match &back {
                Some(app) => save.on_hover_text(format!("Saves, and sends the edited picture back to {app}")),
                None => save,
            };
            if save.clicked() {
                match self.save().and_then(|()| self.give_back(host)) {
                    Ok(Some(text)) => host.toast(text),
                    Ok(None) => host.toast("Folio project saved".into()),
                    Err(error) => host.error(error),
                }
            }
            if ui
                .button("Preview")
                .on_hover_text("Swipe through the carousel")
                .clicked()
            {
                self.preview_index = Some(self.selected);
            }
            ui.menu_button("File", |ui| {
                if ui.button("Open a project file…").clicked() {
                    ui.close();
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("Folio project", &["json"])
                        .pick_file()
                    {
                        // Opened as a new project in the folder, as Electron imports one.
                        match storage::load(&path) {
                            Ok(mut project) => {
                                project.extra.remove("folderFileName");
                                project.extra.remove("libraryId");
                                match self.open(project) {
                                    Ok(()) => self.edited_at = Some(Instant::now()),
                                    Err(error) => self.errors.push(error),
                                }
                            }
                            Err(error) => self.errors.push(error),
                        }
                    }
                }
                if ui.button("Save a copy to file…").clicked() {
                    ui.close();
                    let name = format!("{}.folio.json", storage::safe_name(&self.project.name));
                    if let Some(path) = rfd::FileDialog::new()
                        .set_file_name(name)
                        .add_filter("Folio project", &["json"])
                        .save_file()
                    {
                        let mut copy = self.project.clone();
                        copy.extra.remove("folderFileName");
                        let written = serde_json::to_string_pretty(&copy)
                            .map_err(|e| e.to_string())
                            .and_then(|json| {
                                std::fs::write(&path, json).map_err(|e| e.to_string())
                            });
                        match written {
                            Ok(()) => self.notice = Some("Project file saved.".into()),
                            Err(error) => self.errors.push(format!("{} couldn't be written: {error}", path.display())),
                        }
                    }
                }
            });
            if ui
                .button("Copy slide")
                .on_hover_text("This slide as a picture on the clipboard, to paste anywhere")
                .clicked()
            {
                let pixmap = render::slide(&self.project, self.selected.min(self.project.slides.len() - 1), &mut self.pictures).0;
                // Plain RGBA, so a transparent slide stays see-through where the paste supports it.
                let picture = arboard::ImageData { width: pixmap.width() as usize, height: pixmap.height() as usize, bytes: render::unpremultiplied(&pixmap).into() };
                match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_image(picture)) {
                    Ok(()) => host.toast("Slide copied".into()),
                    Err(error) => host.error(format!("Couldn't copy the slide: {error}")),
                }
            }
            let kind = self.export_as.name();
            if ui
                .button("Export slide")
                .on_hover_text(format!("This slide as a {kind}, into Files"))
                .clicked()
            {
                self.export(Some(self.selected));
            }
            if ui
                .button("Export carousel")
                .on_hover_text(format!("Every slide as numbered {kind}s in a ZIP (one slide: a {kind})"))
                .clicked()
            {
                self.export(None);
            }
            let see_through = self.project.slides.iter().any(|s| s.transparent);
            egui::ComboBox::from_id_salt("folio-export-as")
                .selected_text(kind)
                .width(64.0)
                .show_ui(ui, |ui| {
                    for picture in render::Picture::ALL {
                        let hint = if picture.keeps_transparency() {
                            "Keeps transparent backgrounds see-through"
                        } else {
                            "No transparency: transparent slides get their background color"
                        };
                        ui.selectable_value(&mut self.export_as, picture, picture.name()).on_hover_text(hint);
                    }
                })
                .response
                .on_hover_text("What exports are saved as");
            if see_through && !self.export_as.keeps_transparency() {
                ui.label(egui::RichText::new("JPG can't be see-through: transparent slides get their background color").font(font::ui(12.0)).color(color::INK_MUTED));
            }
        });
    }

    /// Electron Folio's exports: one slide as `<name>.png`; a carousel as `<name>.zip` of `01-<name>.png`… (or
    /// `.webp` / `.jpg`, as picked beside the buttons). It's drawn in the background, as it is now.
    fn export(&mut self, only: Option<usize>) {
        let slides: Vec<usize> = only.map_or_else(|| (0..self.project.slides.len()).collect(), |i| vec![i]);
        let (drawn, stop) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
        let (send, result) = channel();
        self.exports.push(Exporting {
            id: format!("export-{}", new_id()),
            name: storage::safe_name(&self.project.name),
            slides: slides.len(),
            drawn: drawn.clone(),
            stop: stop.clone(),
            started: Instant::now(),
            result,
        });
        let (project, folder, kind) = (self.project.clone(), self.place.exports_dir.clone(), self.export_as);
        std::thread::spawn(move || {
            let _ = send.send(draw(&project, &slides, kind, &folder, &drawn, &stop));
        });
    }

    /// Takes in the exports that are over.
    fn finish_exports(&mut self, host: &mut dyn Host) {
        self.exports.retain(|export| {
            let result = match export.result.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Disconnected) => Err("It stopped unexpectedly.".into()),
            };
            match result {
                Ok(path) => host.exported(path),
                Err(_) if export.stop.load(Ordering::Relaxed) => host.toast(format!("Stopped exporting {}", export.name)),
                Err(error) => host.error(format!("{} couldn't be exported: {error}", export.name)),
            }
            false
        });
    }

    /// Saves a moment after the last edit.
    fn autosave(&mut self, ctx: &egui::Context) {
        let Some(at) = self.edited_at else { return };
        if at.elapsed() <= Duration::from_millis(800) {
            return ctx.request_repaint_after(Duration::from_millis(850));
        }
        match self.save() {
            Ok(()) => self.unsaved = false,
            Err(error) => {
                // It's tried again in a few seconds, which only has to be said once.
                self.edited_at = Some(Instant::now() + Duration::from_secs(4));
                if !std::mem::replace(&mut self.unsaved, true) {
                    self.errors.push(format!("{} couldn't be saved: {error}", self.project.name));
                }
                ctx.request_repaint_after(Duration::from_secs(5));
            }
        }
    }

    /// Passes on what there is to say.
    fn tell(&mut self, host: &mut dyn Host) {
        if let Some(notice) = self.notice.take() {
            host.toast(notice);
        }
        for error in self.errors.drain(..) {
            host.error(error);
        }
    }

    fn slides(&mut self, ui: &mut Ui) {
        ui.label(
            egui::RichText::new("Slides")
                .font(font::bold(14.0))
                .color(color::INK),
        );
        let count = self.project.slides.len();
        // Each slide's picture, redrawn one a frame once the slide (or the look they all share) has changed and
        // the pointer is up.
        let p = &self.project;
        let look = format!("{}|{}|{}|{}|{}|{}|{:?}|{count}", p.format, p.theme, p.accent, p.font, p.brand, p.handle, p.direction);
        self.thumbs.resize_with(count, || None);
        if !ui.input(|i| i.pointer.any_down()) {
            let stale = (0..count).find(|&i| self.thumbs[i].as_ref().is_none_or(|(slide, drawn, _)| slide != &self.project.slides[i] || drawn != &look));
            if let Some(i) = stale {
                let texture = Self::thumbnail(ui.ctx(), format!("folio-thumb-{i}"), &self.project, i, &mut self.pictures, 264);
                self.thumbs[i] = Some((self.project.slides[i].clone(), look.clone(), texture));
                ui.ctx().request_repaint();
            }
        }
        let size = vec2(132.0, 132.0 * self.project.height() / self.project.width());
        egui::ScrollArea::vertical()
            .id_salt("folio-slides")
            .max_height(ui.available_height() - 120.0)
            .show(ui, |ui| {
                for i in 0..count {
                    let layout = LAYOUTS
                        .iter()
                        .find(|l| l.0 == self.project.slides[i].layout)
                        .map_or("", |l| l.1);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(format!("{:02}", i + 1)).font(font::ui(12.0)).color(if i == self.selected { color::INK } else { color::INK_MUTED }));
                        let button = match &self.thumbs[i] {
                            Some((_, _, texture)) => ui.add(egui::Button::image(egui::Image::new(texture).fit_to_exact_size(size)).selected(i == self.selected)),
                            None => ui.add_sized(size, egui::Button::new("…").selected(i == self.selected)),
                        };
                        if button.on_hover_text(layout).clicked() {
                            self.selected = i;
                            self.picked.clear();
                        }
                    });
                }
            });
        ui.separator();
        ui.menu_button("+ Add slide", |ui| {
            // Designs are blank slides with a few elements to start from; layouts fill themselves in from the copy.
            ui.label(egui::RichText::new("Designs").font(font::ui(12.0)).color(color::INK_MUTED));
            for (id, name, description) in designs::DESIGNS {
                if ui.button(name).on_hover_text(description).clicked() {
                    if count < 20 {
                        let slide = designs::slide(id, &self.project, &mut new_id);
                        self.project.slides.insert(self.selected + 1, slide);
                        self.selected += 1;
                        self.picked.clear();
                    } else {
                        self.notice = Some("A carousel can have up to 20 slides".into());
                    }
                    ui.close();
                }
            }
            ui.separator();
            ui.label(egui::RichText::new("Layouts").font(font::ui(12.0)).color(color::INK_MUTED));
            for (id, name, icon, description) in LAYOUTS.into_iter().filter(|l| l.0 != "blank") {
                if ui
                    .button(format!("{icon}  {name}"))
                    .on_hover_text(description)
                    .clicked()
                {
                    if count < 20 {
                        self.project
                            .slides
                            .insert(self.selected + 1, Slide::new(id, new_id()));
                        self.selected += 1;
                    } else {
                        self.notice = Some("A carousel can have up to 20 slides".into());
                    }
                    ui.close();
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(count < 20, egui::Button::new("Duplicate"))
                .clicked()
            {
                let mut copy = self.project.slides[self.selected].clone();
                copy.id = new_id();
                self.project.slides.insert(self.selected + 1, copy);
                self.selected += 1;
            }
            if ui
                .add_enabled(self.selected > 0, egui::Button::new("↑"))
                .on_hover_text("Move earlier")
                .clicked()
            {
                self.project.slides.swap(self.selected, self.selected - 1);
                self.selected -= 1;
            }
            if ui
                .add_enabled(self.selected + 1 < count, egui::Button::new("↓"))
                .on_hover_text("Move later")
                .clicked()
            {
                self.project.slides.swap(self.selected, self.selected + 1);
                self.selected += 1;
            }
            if ui
                .add_enabled(count > 1, egui::Button::new("Delete"))
                .clicked()
            {
                self.project.slides.remove(self.selected);
                self.selected = self.selected.min(self.project.slides.len() - 1);
            }
        });
    }

    fn details(&mut self, ui: &mut Ui) {
        ui.label(
            egui::RichText::new("Slide details")
                .font(font::bold(14.0))
                .color(color::INK),
        );
        let slide = self.slide();
        let mut layout = slide.layout.clone();
        egui::ComboBox::from_label("Layout")
            .selected_text(LAYOUTS.iter().find(|l| l.0 == layout).map_or("", |l| l.1))
            .show_ui(ui, |ui| {
                for (id, name, ..) in LAYOUTS {
                    ui.selectable_value(&mut layout, id.to_owned(), name);
                }
            });
        let changed = layout != slide.layout;
        slide.layout = layout;
        if changed {
            self.apply_layout_extras();
        }
        ui.horizontal(|ui| {
            if ui.button("Pick a layout…").clicked() {
                self.show_layouts = true;
            }
            if references_folder().is_some()
                && ui
                    .button("Figma references…")
                    .on_hover_text("The 36 original layout references")
                    .clicked()
            {
                self.show_references = true;
                self.reference_look = (
                    if self.project.height() <= self.project.width() {
                        "Square"
                    } else {
                        "Portrait"
                    }
                    .into(),
                    if self.project.theme == "dark" {
                        "Dark"
                    } else {
                        "Light"
                    }
                    .into(),
                );
            }
        });
        if self.slide().layout == "blank" {
            ui.label(egui::RichText::new("A blank slide shows only its background and the elements you add.").font(font::ui(12.0)).color(color::INK_MUTED));
        }
        // A blank slide has no copy of its own to fill in: its words are elements.
        if self.slide().layout != "blank" {
        let slide = self.slide();
        ui.label("Eyebrow");
        ui.add(egui::TextEdit::singleline(&mut slide.eyebrow).desired_width(f32::INFINITY));
        ui.label("Title");
        ui.add(
            egui::TextEdit::multiline(&mut slide.title)
                .desired_rows(2)
                .desired_width(f32::INFINITY),
        );
        ui.label("Body");
        ui.add(
            egui::TextEdit::multiline(&mut slide.body)
                .desired_rows(3)
                .desired_width(f32::INFINITY),
        );
        if slide.layout == "checklist" {
            ui.label("Checklist");
            for item in &mut slide.items {
                ui.add(egui::TextEdit::singleline(item).desired_width(f32::INFINITY));
            }
            ui.horizontal(|ui| {
                if slide.items.len() < 5 && ui.small_button("+ item").clicked() {
                    slide.items.push("Another step".into());
                }
                if slide.items.len() > 1 && ui.small_button("− item").clicked() {
                    slide.items.pop();
                }
            });
        }
        ui.add(
            egui::Slider::new(&mut slide.title_size, 44.0..=120.0)
                .step_by(1.0)
                .text("Title size"),
        );
        ui.checkbox(&mut slide.texture, "Background texture");
        ui.checkbox(&mut slide.swipe, "Swipe cue and page number");
        let layout = slide.layout.clone();
        let pictures: &[(&str, bool)] = match layout.as_str() {
            "image-center" | "image-left" | "image-right" => &[("Picture", false)],
            "compare" => &[("Left picture", false), ("Right picture", true)],
            _ => &[],
        };
        for &(label, second) in pictures {
            ui.horizontal(|ui| {
                if ui.button(format!("{label}…")).clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("Pictures", &["png", "jpg", "jpeg", "webp"])
                        .pick_file()
                    {
                        match picture_url(&path) {
                            Ok(url) => {
                                let slide = self.slide();
                                if second {
                                    slide.image2 = url
                                } else {
                                    slide.image = url
                                }
                            }
                            Err(error) => self.errors.push(error),
                        }
                    }
                }
                let slide = self.slide();
                let set = if second {
                    &mut slide.image2
                } else {
                    &mut slide.image
                };
                if !set.is_empty() && ui.small_button("Remove").clicked() {
                    set.clear();
                }
            });
        }
        }
        if self.slide().layout == "blank" && !self.slide().transparent {
            let theme = if self.project.theme == "dark" { "#151716" } else { "#fff2ed" };
            let slide = self.slide();
            ui.horizontal(|ui| {
                ui.label("Background");
                let mut fill = slide.background.clone().unwrap_or_else(|| theme.to_owned());
                if canvas::color_button(ui, &mut fill) {
                    slide.background = Some(fill);
                }
                if slide.background.is_some() && ui.small_button("Use the theme's").clicked() {
                    slide.background = None;
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            let slide = self.slide();
            ui.checkbox(&mut slide.transparent, "Transparent background")
                .on_hover_text("No fill behind this slide: PNG and WebP exports keep it see-through (the checkerboard shows where). JPG fills it with the background color.");
            let transparent = slide.transparent;
            let all = self.project.slides.iter().all(|s| s.transparent == transparent);
            if !all
                && ui
                    .small_button("Every slide")
                    .on_hover_text(if transparent { "Make the whole carousel transparent" } else { "Give every slide its background back" })
                    .clicked()
            {
                for slide in &mut self.project.slides {
                    slide.transparent = transparent;
                }
            }
        });
        ui.separator();
        ui.label(
            egui::RichText::new("Brand kit")
                .font(font::bold(14.0))
                .color(color::INK),
        );
        let project = &mut self.project;
        ui.add(
            egui::TextEdit::singleline(&mut project.brand)
                .desired_width(f32::INFINITY)
                .hint_text("Name"),
        );
        ui.add(
            egui::TextEdit::singleline(&mut project.handle)
                .desired_width(f32::INFINITY)
                .hint_text("@handle"),
        );
        let channel = |i: usize| {
            u8::from_str_radix(project.accent.get(i..i + 2).unwrap_or("00"), 16).unwrap_or(0)
        };
        let mut rgb = [channel(1), channel(3), channel(5)];
        ui.horizontal(|ui| {
            ui.label("Accent");
            if egui::color_picker::color_edit_button_srgb(ui, &mut rgb).changed() {
                project.accent = format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2]);
            }
            egui::ComboBox::from_id_salt("folio-font")
                .selected_text(&project.font)
                .show_ui(ui, |ui| {
                    for name in FONTS {
                        ui.selectable_value(&mut project.font, name.to_owned(), name);
                    }
                });
        });
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut project.theme, "light".into(), "Light");
            ui.selectable_value(&mut project.theme, "dark".into(), "Dark");
            ui.separator();
            if let Some([w, h]) = project.custom_size {
                ui.selectable_value(&mut project.format, "custom".into(), "Picture's size").on_hover_text(format!("{w} × {h}"));
            }
            for (id, name, w, h) in FORMATS {
                ui.selectable_value(&mut project.format, id.into(), name).on_hover_text(format!("{w} × {h}"));
            }
        });
        let mut rtl = project.direction.as_deref() == Some("rtl");
        if ui.checkbox(&mut rtl, "Right-to-left (Arabic)").changed() {
            project.direction = rtl.then(|| "rtl".to_owned());
        }
    }

    /// A picture as a movable element, 440 px on its longer side, centered (Electron's `addImageLayer`).
    fn add_image_layer(&mut self, path: &Path) -> Result<(), String> {
        let url = picture_url(path)?;
        let (w, h) = image::image_dimensions(path).map_err(|e| e.to_string())?;
        self.add_image_data(url, w, h, None)
    }

    fn add_image_data(
        &mut self,
        url: String,
        w: u32,
        h: u32,
        at: Option<(f32, f32)>,
    ) -> Result<(), String> {
        if w == 0 || h == 0 {
            return Err("The picture is empty".into());
        }
        let scale = 440.0 / w.max(h) as f32;
        let (width, height) = (
            (w as f32 * scale).round().max(40.0),
            (h as f32 * scale).round().max(40.0),
        );
        let (slide_w, slide_h) = (self.project.width(), self.project.height());
        let slide = self.slide();
        if slide.layers.len() >= MAX_LAYERS {
            return Err(format!("A slide can have up to {MAX_LAYERS} elements."));
        }
        let id = new_id();
        let (x, y) = at.unwrap_or(((slide_w - width) / 2.0, (slide_h - height) / 2.0));
        slide.layers.push(Layer {
            id: id.clone(),
            kind: "image".into(),
            x: x.clamp(0.0, slide_w - width).round(),
            y: y.clamp(0.0, slide_h - height).round(),
            width,
            height,
            src: Some(url),
            ..Layer::default()
        });
        self.picked = vec![id];
        Ok(())
    }

    fn canvas(&mut self, ui: &mut Ui) {
        let area = ui.max_rect().shrink(12.0);
        let index = self.selected.min(self.project.slides.len() - 1);
        let stale = self
            .preview
            .as_ref()
            .is_none_or(|(_, project, i)| *project != self.project || *i != index);
        if stale {
            let (pixmap, reduced) = render::slide(&self.project, index, &mut self.pictures);
            let pixmap = render::on_checkerboard(pixmap);
            let image = egui::ColorImage::from_rgba_premultiplied(
                [pixmap.width() as usize, pixmap.height() as usize],
                pixmap.data(),
            );
            self.reduced = reduced;
            match &mut self.preview {
                Some((texture, project, i)) => {
                    texture.set(image, TextureOptions::LINEAR);
                    (*project, *i) = (self.project.clone(), index);
                }
                None => {
                    self.preview = Some((
                        ui.ctx()
                            .load_texture("folio-slide", image, TextureOptions::LINEAR),
                        self.project.clone(),
                        index,
                    ))
                }
            }
        }
        let (w, h) = (self.project.width(), self.project.height());
        let scale = (area.width() / w).min((area.height() - 24.0) / h);
        let rect = Rect::from_center_size(
            pos2(area.center().x, area.top() + h * scale / 2.0),
            vec2(w * scale, h * scale),
        );
        self.slide_rect = Some(rect);
        if let Some((texture, ..)) = &self.preview {
            ui.painter().image(
                texture.id(),
                rect,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        if self.reduced {
            ui.painter().text(
                pos2(rect.left(), rect.bottom() + 6.0),
                egui::Align2::LEFT_TOP,
                "Some text was made smaller or cut to fit this slide.",
                font::ui(12.0),
                color::INK_MUTED,
            );
        }
        let area = ui.max_rect();
        self.elements(ui, rect, scale, area);
    }

    /// Electron's preview: one slide at a time, large, with arrows (and the arrow keys) to swipe through.
    fn preview_window(&mut self, ui: &mut Ui) {
        let Some(index) = self.preview_index else {
            return;
        };
        let count = self.project.slides.len();
        let index = index.min(count - 1);
        if self
            .preview_big
            .as_ref()
            .is_none_or(|(_, project, i)| *project != self.project || *i != index)
        {
            let pixmap = render::on_checkerboard(render::slide(&self.project, index, &mut self.pictures).0);
            let image = egui::ColorImage::from_rgba_premultiplied(
                [pixmap.width() as usize, pixmap.height() as usize],
                pixmap.data(),
            );
            self.preview_big = Some((
                ui.ctx()
                    .load_texture("folio-preview-big", image, TextureOptions::LINEAR),
                self.project.clone(),
                index,
            ));
        }
        let (left, right) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
            )
        });
        let mut go = if left {
            index.checked_sub(1)
        } else if right && index + 1 < count {
            Some(index + 1)
        } else {
            None
        };
        let height = (ui.ctx().content_rect().height() - 160.0).max(300.0);
        let modal = egui::Modal::new(ui.scope_id().with("folio-preview")).show(ui.ctx(), |ui| {
            ui.label(egui::RichText::new("Take it for a swipe.").font(font::bold(18.0)));
            if let Some((texture, ..)) = &self.preview_big {
                let size = texture.size_vec2();
                let width = (ui.ctx().content_rect().width() - 120.0).max(300.0);
                ui.add(egui::Image::new(texture).fit_to_exact_size(size * (height / size.y).min(width / size.x)));
            }
            ui.horizontal(|ui| {
                if ui.add_enabled(index > 0, egui::Button::new("←")).clicked() {
                    go = Some(index - 1);
                }
                ui.label(format!("{} / {}", index + 1, count));
                if ui
                    .add_enabled(index + 1 < count, egui::Button::new("→"))
                    .clicked()
                {
                    go = Some(index + 1);
                }
            });
        });
        if let Some(next) = go {
            self.preview_index = Some(next);
        } else if modal.should_close() {
            self.preview_index = None;
        }
    }

    /// Electron's reference library: the original Figma layouts for a size and theme; picking one applies its layout
    /// to the slide and its size and theme to the project. The panoramic navy original starts the navy carousel.
    fn references_window(&mut self, ui: &mut Ui) {
        if !self.show_references {
            return;
        }
        let Some(folder) = references_folder() else {
            return;
        };
        let (format, theme) = self.reference_look.clone();
        let mut names: Vec<String> = REFERENCE_NAMES
            .iter()
            .map(|name| {
                let stem = format!("Size={format}, Theme={theme}, Sections={name}");
                if folder.join(format!("{stem}.svg")).is_file() {
                    format!("{stem}.svg")
                } else {
                    format!("{stem}.png")
                }
            })
            .collect();
        names.push("Untitled.png".into());
        // One new picture a frame.
        if let Some(name) = names
            .iter()
            .find(|n| !self.reference_pictures.contains_key(*n))
        {
            let texture = reference_picture(&folder.join(name)).map(|image| {
                ui.ctx()
                    .load_texture(format!("folio-ref-{name}"), image, TextureOptions::LINEAR)
            });
            self.reference_pictures.insert(name.clone(), texture);
            ui.ctx().request_repaint();
        }
        let mut picked = None;
        let modal = egui::Modal::new(ui.scope_id().with("folio-references")).show(ui.ctx(), |ui| {
            ui.set_width(640.0);
            ui.label(egui::RichText::new("Your Figma references").font(font::bold(18.0)));
            ui.label(
                egui::RichText::new("Choose a reference to apply its layout, format and theme.")
                    .color(color::INK_MUTED),
            );
            ui.horizontal(|ui| {
                for look in ["Portrait", "Square"] {
                    ui.selectable_value(&mut self.reference_look.0, look.into(), look);
                }
                ui.separator();
                for look in ["Light", "Dark"] {
                    ui.selectable_value(&mut self.reference_look.1, look.into(), look);
                }
            });
            egui::ScrollArea::vertical()
                .id_salt("folio-references-grid")
                .max_height(480.0)
                .show(ui, |ui| {
                    egui::Grid::new("folio-reference-grid")
                        .spacing([10.0, 10.0])
                        .show(ui, |ui| {
                            for (i, name) in names.iter().enumerate() {
                                if i > 0 && i % 4 == 0 {
                                    ui.end_row();
                                }
                                ui.vertical(|ui| {
                                    let label = if i < REFERENCE_NAMES.len() {
                                        REFERENCE_NAMES[i]
                                    } else {
                                        "Navy ribbon carousel"
                                    };
                                    let clicked = match self.reference_pictures.get(name) {
                                        Some(Some(texture)) => ui
                                            .add(egui::Button::image(
                                                egui::Image::new(texture)
                                                    .fit_to_exact_size(vec2(130.0, 162.0)),
                                            ))
                                            .clicked(),
                                        Some(None) => ui
                                            .add_sized(
                                                [130.0, 162.0],
                                                egui::Button::new("(missing)"),
                                            )
                                            .clicked(),
                                        None => ui
                                            .add_sized([130.0, 162.0], egui::Button::new("…"))
                                            .clicked(),
                                    };
                                    ui.label(egui::RichText::new(label).font(font::ui(12.0)));
                                    if clicked {
                                        picked = Some(i);
                                    }
                                });
                            }
                        });
                });
        });
        if let Some(i) = picked {
            if i < REFERENCE_NAMES.len() {
                self.slide().layout = LAYOUTS[i].0.into();
                self.project.format = format.to_lowercase();
                self.project.theme = theme.to_lowercase();
                self.notice = Some(format!("{} layout applied.", LAYOUTS[i].1));
            } else {
                match self.open(samples::navy(&mut new_id)) {
                    Ok(()) => self.edited_at = Some(Instant::now()),
                    Err(error) => self.errors.push(error),
                }
            }
            self.show_references = false;
        } else if modal.should_close() {
            self.show_references = false;
        }
    }

    /// Picking the navy ribbon layout also sets its look, as Electron's layout grid does.
    fn apply_layout_extras(&mut self) {
        if self.slide().layout == "navy-ribbon" {
            (self.project.theme, self.project.accent) = ("dark".into(), "#f3ddc1".into());
            let slide = self.slide();
            slide.eyebrow.clear();
            slide.swipe = false;
        }
    }

    /// A slide drawn small, as a texture (covers and layout thumbnails).
    fn thumbnail(
        ctx: &egui::Context,
        name: String,
        project: &Project,
        index: usize,
        pictures: &mut Pictures,
        width: u32,
    ) -> TextureHandle {
        let pixmap = render::on_checkerboard(render::slide(project, index, pictures).0);
        let full =
            image::RgbaImage::from_raw(pixmap.width(), pixmap.height(), pixmap.data().to_vec())
                .unwrap();
        let small =
            image::imageops::thumbnail(&full, width, width * pixmap.height() / pixmap.width());
        let image = egui::ColorImage::from_rgba_premultiplied(
            [small.width() as usize, small.height() as usize],
            small.as_raw(),
        );
        ctx.load_texture(name, image, TextureOptions::LINEAR)
    }

    /// Electron's layout grid: each layout drawn as a sample square slide in this project's brand; picking one sets
    /// the current slide's layout.
    fn layouts_window(&mut self, ui: &mut Ui) {
        if !self.show_layouts {
            return;
        }
        let brand = (
            self.project.accent.clone(),
            self.project.theme.clone(),
            self.project.font.clone(),
        );
        if self
            .layout_thumbs
            .as_ref()
            .is_none_or(|(drawn, _)| *drawn != brand)
        {
            let thumbs = LAYOUTS
                .iter()
                .map(|(id, name, ..)| {
                    let navy = *id == "navy-ribbon";
                    let mut slide = Slide::new(id, String::new());
                    slide.eyebrow = if navy {
                        String::new()
                    } else {
                        "YOUR STORY".into()
                    };
                    slide.title = match *id {
                        "navy-ribbon" => "What Is A\nQR Code?",
                        "quote" => "A thought worth sharing.",
                        "thank-you" => "Thank you.",
                        "introduction" => "Your next\nbig idea.",
                        _ => "Title space",
                    }
                    .into();
                    slide.body = if navy {
                        String::new()
                    } else {
                        "A little room for your ideas.".into()
                    };
                    (slide.title_size, slide.swipe) = (104.0, !navy);
                    slide.items = vec![
                        "First idea".into(),
                        "Second idea".into(),
                        "Third idea".into(),
                    ];
                    let sample = Project {
                        accent: if navy {
                            "#f3ddc1".into()
                        } else {
                            self.project.accent.clone()
                        },
                        format: "square".into(),
                        brand: "YOUR STUDIO".into(),
                        handle: "@yourstudio".into(),
                        slides: vec![slide],
                        ..self.project.clone()
                    };
                    Self::thumbnail(
                        ui.ctx(),
                        format!("folio-layout-{name}"),
                        &sample,
                        0,
                        &mut self.pictures,
                        180,
                    )
                })
                .collect();
            self.layout_thumbs = Some((brand, thumbs));
        }
        let current = self.slide().layout.clone();
        let mut picked = None;
        let modal = egui::Modal::new(ui.scope_id().with("folio-layouts")).show(ui.ctx(), |ui| {
            ui.set_width(620.0);
            ui.label(egui::RichText::new("Pick a layout").font(font::bold(18.0)));
            let thumbs = &self.layout_thumbs.as_ref().unwrap().1;
            egui::Grid::new("folio-layout-grid")
                .spacing([10.0, 10.0])
                .show(ui, |ui| {
                    for (i, ((id, name, _, description), texture)) in
                        LAYOUTS.iter().zip(thumbs).enumerate()
                    {
                        ui.vertical(|ui| {
                            let image =
                                egui::Image::new(texture).fit_to_exact_size(vec2(110.0, 110.0));
                            let response = ui
                                .add(egui::Button::image(image).selected(*id == current))
                                .on_hover_text(*description);
                            ui.label(egui::RichText::new(*name).font(font::ui(12.0)));
                            if response.clicked() {
                                picked = Some(id.to_string());
                            }
                        });
                        if i % 5 == 4 {
                            ui.end_row();
                        }
                    }
                });
        });
        if let Some(id) = picked {
            self.slide().layout = id;
            self.apply_layout_extras();
            self.show_layouts = false;
        } else if modal.should_close() {
            self.show_layouts = false;
        }
    }

    /// Electron's project gallery: every project in the folder by its cover, searchable by name.
    fn projects_window(&mut self, ui: &mut Ui) {
        if !self.show_projects {
            return;
        }
        let docs = storage::list(&self.place);
        // One new cover a frame, so a big folder opens at once and fills in.
        if let Some(doc) = docs.iter().find(|d| {
            self.covers
                .get(&d.id)
                .is_none_or(|(at, _)| *at != d.saved_at)
        }) {
            if let Ok(project) = storage::load_document(&self.place, &doc.id) {
                let texture = Self::thumbnail(
                    ui.ctx(),
                    format!("folio-cover-{}", doc.id),
                    &project,
                    0,
                    &mut self.pictures,
                    160,
                );
                self.covers.insert(doc.id.clone(), (doc.saved_at, texture));
            }
            ui.ctx().request_repaint();
        }
        let mut opened = None;
        let modal = egui::Modal::new(ui.scope_id().with("folio-projects")).show(ui.ctx(), |ui| {
            ui.set_width(640.0);
            ui.label(egui::RichText::new("Open a project").font(font::bold(18.0)));
            ui.label(
                egui::RichText::new("Choose a carousel by its cover to continue editing.")
                    .color(color::INK_MUTED),
            );
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("Search projects")
                    .desired_width(f32::INFINITY),
            );
            let query = self.search.to_lowercase();
            egui::ScrollArea::vertical()
                .id_salt("folio-gallery")
                .max_height(460.0)
                .show(ui, |ui| {
                    // Four covers a row (a wrapping layout doesn't wrap columns of widgets).
                    egui::Grid::new("folio-gallery-grid")
                        .spacing([10.0, 12.0])
                        .show(ui, |ui| {
                            for (i, doc) in docs
                                .iter()
                                .filter(|d| d.name.to_lowercase().contains(&query))
                                .enumerate()
                            {
                                if i > 0 && i % 4 == 0 {
                                    ui.end_row();
                                }
                                ui.vertical(|ui| {
                                    ui.set_width(140.0);
                                    let clicked = match self.covers.get(&doc.id) {
                                        Some((_, texture)) => {
                                            // Kept in shape, inside the same box whatever the slide size.
                                            let size = texture.size_vec2();
                                            let fit = size * (130.0 / size.x).min(162.0 / size.y);
                                            ui.add(egui::Button::image(
                                                egui::Image::new(texture).fit_to_exact_size(fit),
                                            ))
                                            .clicked()
                                        }
                                        None => ui
                                            .add_sized([130.0, 162.0], egui::Button::new("…"))
                                            .clicked(),
                                    };
                                    let name: String = doc.name.chars().take(34).collect();
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(name).font(font::ui(12.0)),
                                        )
                                        .wrap(),
                                    );
                                    ui.label(
                                        egui::RichText::new(&doc.detail)
                                            .font(font::ui(11.0))
                                            .color(color::INK_MUTED),
                                    );
                                    if clicked {
                                        opened = Some(doc.id.clone());
                                    }
                                });
                            }
                        });
                });
        });
        if let Some(id) = opened {
            if let Err(error) =
                storage::load_document(&self.place, &id).and_then(|project| self.open(project))
            {
                self.errors.push(error);
            }
            self.show_projects = false;
        } else if modal.should_close() {
            self.show_projects = false;
        }
    }
}

impl CanopyApp for Folio {
    fn ui(&mut self, ui: &mut Ui, host: &mut dyn Host) {
        let before = self.project.clone();
        let keys = host.focused() && !ui.ctx().egui_wants_keyboard_input() && self.preview_index.is_none();
        // With elements picked the arrows nudge them; otherwise they go through the slides, as Page Up and Down
        // always do.
        let nudged = keys && self.element_keys(ui);
        if keys {
            let (undo, redo, left, right) = ui.input(|i| {
                (
                    i.modifiers.command && i.key_pressed(egui::Key::Z) && !i.modifiers.shift,
                    i.modifiers.command
                        && (i.key_pressed(egui::Key::Y)
                            || (i.modifiers.shift && i.key_pressed(egui::Key::Z))),
                    i.key_pressed(egui::Key::PageUp) || (!nudged && (i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::ArrowUp))),
                    i.key_pressed(egui::Key::PageDown) || (!nudged && (i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::ArrowDown))),
                )
            });
            if undo {
                if let Some(previous) = self.undo.pop() {
                    self.redo
                        .push(std::mem::replace(&mut self.project, previous));
                }
            } else if redo {
                if let Some(next) = self.redo.pop() {
                    self.undo.push(std::mem::replace(&mut self.project, next));
                }
            }
            if left && self.selected > 0 {
                self.selected -= 1;
                self.picked.clear();
            }
            if right && self.selected + 1 < self.project.slides.len() {
                self.selected += 1;
                self.picked.clear();
            }
        }
        // egui delivers clipboard images as a paste event; text fields retain normal text paste.
        let pasted = if host.focused()
            && !ui.ctx().egui_wants_keyboard_input()
            && self.preview_index.is_none()
        {
            let (image, text_paste) = ui.input(|i| {
                (
                    i.events.iter().find_map(|event| match event {
                        egui::Event::PasteImage(image) => Some(image.clone()),
                        _ => None,
                    }),
                    i.events
                        .iter()
                        .any(|event| matches!(event, egui::Event::Paste(_))),
                )
            });
            // Some clipboard sources provide text and an image; egui sends only text in that case.
            image.or_else(|| {
                text_paste
                    .then(|| {
                        let mut clipboard = arboard::Clipboard::new().ok()?;
                        let image = clipboard.get_image().ok()?;
                        Some(std::sync::Arc::new(
                            egui::ColorImage::from_rgba_unmultiplied(
                                [image.width, image.height],
                                &image.bytes,
                            ),
                        ))
                    })
                    .flatten()
            })
        } else {
            None
        };
        if let Some(image) = pasted {
            let result = (|| -> Result<(), String> {
                let (w, h) = (
                    u32::try_from(image.size[0]).map_err(|e| e.to_string())?,
                    u32::try_from(image.size[1]).map_err(|e| e.to_string())?,
                );
                let pixels: Vec<u8> = image
                    .pixels
                    .iter()
                    .flat_map(|pixel| pixel.to_srgba_unmultiplied())
                    .collect();
                let rgba =
                    image::RgbaImage::from_raw(w, h, pixels).ok_or("Invalid clipboard image")?;
                let mut png = std::io::Cursor::new(Vec::new());
                image::DynamicImage::ImageRgba8(rgba)
                    .write_to(&mut png, image::ImageFormat::Png)
                    .map_err(|e| e.to_string())?;
                let bytes = png.into_inner();
                if bytes.len() > 15 * 1024 * 1024 {
                    return Err("Use photos under 15 MB".into());
                }
                self.add_image_data(
                    format!(
                        "data:image/png;base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(bytes)
                    ),
                    w,
                    h,
                    None,
                )
            })();
            if let Err(error) = result {
                self.errors.push(error);
            }
        } else if keys && ui.input(|i| i.events.iter().any(|event| matches!(event, egui::Event::Paste(_)))) {
            // No picture on the clipboard: Ctrl+V pastes the elements copied here.
            self.paste_layers();
        }
        if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::S)) {
            // Like the Save button: a picture another app sent goes back to it.
            match self.save().and_then(|()| self.give_back(host)) {
                Ok(Some(text)) => host.toast(text),
                Ok(None) => {}
                Err(error) => host.error(error),
            }
        }
        let rect = ui.max_rect();
        let top = Rect::from_min_size(rect.min, vec2(rect.width(), 40.0));
        ui.scope_builder(
            UiBuilder::new().max_rect(top.shrink2(vec2(6.0, 4.0))),
            |ui| self.toolbar(ui, host),
        );
        let body = Rect::from_min_max(pos2(rect.left(), top.bottom() + 4.0), rect.max);
        let left = Rect::from_min_size(body.min, vec2(200.0, body.height()));
        let right = Rect::from_min_max(pos2(body.right() - 300.0, body.top()), body.max);
        let middle = Rect::from_min_max(
            pos2(left.right() + 6.0, body.top()),
            pos2(right.left() - 6.0, body.bottom()),
        );
        for panel in [left, right] {
            ui.painter()
                .rect_filled(panel, 8.0, Color32::from_rgb(31, 37, 48));
        }
        ui.scope_builder(UiBuilder::new().max_rect(left.shrink(8.0)), |ui| {
            self.slides(ui)
        });
        ui.scope_builder(UiBuilder::new().max_rect(right.shrink(8.0)), |ui| {
            egui::ScrollArea::vertical()
                .id_salt("folio-details")
                .show(ui, |ui| {
                    self.add_bar(ui);
                    ui.separator();
                    self.inspector(ui);
                    ui.separator();
                    self.details(ui);
                });
        });
        ui.scope_builder(UiBuilder::new().max_rect(middle), |ui| self.canvas(ui));
        self.projects_window(ui);
        self.layouts_window(ui);
        self.preview_window(ui);
        self.references_window(ui);
        self.tell(host);
        if self.project != before {
            // Typing and dragging make one undo step until the keyboard or pointer rests.
            if self.undo.last() != Some(&before) {
                self.undo.push(before);
                if self.undo.len() > 100 {
                    self.undo.remove(0);
                }
            }
            self.redo.clear();
            self.edited_at = Some(Instant::now());
            ui.ctx().request_repaint_after(Duration::from_millis(850));
        }
        if !self.exports.is_empty() {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
    }

    fn tick(&mut self, ctx: &egui::Context, host: &mut dyn Host) {
        self.finish_exports(host);
        self.autosave(ctx);
        self.tell(host);
    }

    fn jobs(&self) -> Vec<Job> {
        let job = |export: &Exporting| Job {
            progress: (export.slides > 1).then(|| export.drawn.load(Ordering::Relaxed) as f32 / export.slides as f32),
            ..Job::new(&export.id, format!("Exporting {}", export.name), export.started)
        };
        self.exports.iter().map(job).collect()
    }

    fn stop_job(&mut self, id: &str) {
        if let Some(export) = self.exports.iter().find(|export| export.id == id) {
            export.stop.store(true, Ordering::Relaxed);
        }
    }

    fn receive(&mut self, files: Vec<SharedFile>, host: &mut dyn Host) -> Receipt {
        self.receive_files(files, None, host)
    }

    fn receive_at(
        &mut self,
        files: Vec<SharedFile>,
        position: egui::Pos2,
        host: &mut dyn Host,
    ) -> Receipt {
        let at = self
            .slide_rect
            .filter(|rect| rect.contains(position))
            .map(|rect| {
                (
                    (position.x - rect.left()) * self.project.width() / rect.width(),
                    (position.y - rect.top()) * self.project.height() / rect.height(),
                )
            });
        self.receive_files(files, at, host)
    }

    fn open_document(&mut self, id: &str, host: &mut dyn Host) {
        if let Some(json) = id.strip_prefix(EDIT_PICTURE) {
            let opened = serde_json::from_str::<PictureRequest>(json)
                .map_err(|_| "Folio couldn't read which picture to edit".to_string())
                .and_then(|request| {
                    let from = app_name(&request.app);
                    self.edit_picture(request).map(|()| from)
                });
            match opened {
                Ok(from) => host.toast(format!("Editing the picture from {from}: Save sends it back")),
                Err(error) => host.error(error),
            }
            return;
        }
        if let Err(error) =
            storage::load_document(&self.place, id).and_then(|project| self.open(project))
        {
            host.error(error);
        }
    }

    fn save(&mut self) -> Result<(), String> {
        // Write the recovery first so a project-folder failure still leaves the current work available.
        let named = self.project.extra.contains_key("folderFileName");
        storage::save_recovery(&self.place, &self.project)?;
        storage::save(&self.place, &mut self.project, new_id)?;
        if !named {
            // The first save gives the project its file. The recovery copy has to know it too, or the next start
            // takes that copy for a new project and saves it a second time.
            storage::save_recovery(&self.place, &self.project)?;
        }
        // Only now: what couldn't be saved still has to be.
        self.edited_at = None;
        Ok(())
    }

    fn title(&self) -> String {
        self.project.name.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, Host, Instant, Path, PathBuf, Place};
    use canopy_ui::CanopyApp;

    /// A host that keeps what it's told.
    #[derive(Default)]
    struct Heard {
        toasts: Vec<String>,
        errors: Vec<String>,
        exported: Vec<PathBuf>,
    }

    impl Host for Heard {
        fn toast(&mut self, text: String) {
            self.toasts.push(text);
        }
        fn exported(&mut self, path: PathBuf) {
            self.exported.push(path);
        }
        fn error(&mut self, text: String) {
            self.errors.push(text);
        }
    }

    fn place(root: &Path) -> Place {
        Place { space: None, projects_dir: root.join("projects"), data_dir: root.join("data"), exports_dir: root.join("Files") }
    }

    /// Ticks, as Canopy does with Folio out of sight, until its exports are done.
    fn finish_exports(app: &mut super::Folio, host: &mut dyn Host) {
        let until = Instant::now() + Duration::from_secs(60);
        while !app.jobs().is_empty() && Instant::now() < until {
            app.tick(&egui::Context::default(), host);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.jobs().is_empty(), "still exporting");
    }

    #[test]
    fn a_carousel_is_exported_out_of_sight_as_it_was_and_can_be_stopped() {
        let root = std::env::temp_dir().join(format!("folio-export-{}", super::new_id()));
        let mut app = super::Folio::new(place(&root));
        let project = super::Project { name: "Trip".into(), ..super::Project::starter(&mut super::new_id) };
        let slides = project.slides.len();
        assert!(slides > 1);
        app.open(project).unwrap();
        let mut host = Heard::default();
        app.export(None);
        let jobs = app.jobs();
        assert_eq!((jobs.len(), jobs[0].title.as_str(), jobs[0].stops), (1, "Exporting Trip", true));
        assert!(jobs[0].progress.is_some());
        // What's changed by then isn't in it.
        app.project.slides.truncate(1);
        finish_exports(&mut app, &mut host);
        assert_eq!((host.exported.as_slice(), host.errors.len()), ([root.join("Files").join("Trip.zip")].as_slice(), 0));
        let zip = zip::ZipArchive::new(std::fs::File::open(&host.exported[0]).unwrap()).unwrap();
        assert_eq!(zip.len(), slides);

        app.export(Some(0));
        assert!(app.jobs()[0].progress.is_none(), "one slide is all or nothing");
        app.stop_job("another one");
        assert!(!app.exports[0].stop.load(super::Ordering::Relaxed));
        app.stop_job(&app.jobs()[0].id);
        finish_exports(&mut app, &mut host);
        // It may have been done by then, but it was stopped or written, not both.
        let written = root.join("Files").join("Trip.png").is_file();
        assert_eq!(host.toasts.contains(&"Stopped exporting Trip".to_owned()), !written);

        // Somewhere it can't be written, it says why.
        std::fs::remove_dir_all(root.join("Files")).unwrap();
        std::fs::write(root.join("Files"), "").unwrap();
        app.export(Some(0));
        finish_exports(&mut app, &mut host);
        assert!(host.errors.len() == 1 && host.errors[0].starts_with("Trip couldn't be exported: "), "{:?}", host.errors);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn edits_that_cannot_be_saved_are_kept_and_it_says_so_once() {
        let root = std::env::temp_dir().join(format!("folio-unsaved-{}", super::new_id()));
        let mut app = super::Folio::new(place(&root));
        app.project.name = "Trip".into();
        let projects = app.place.projects_dir.clone();
        let _ = std::fs::remove_dir_all(&projects);
        // A file where the folder should be.
        std::fs::write(&projects, "").unwrap();
        let (ctx, mut host) = (egui::Context::default(), Heard::default());
        app.edited_at = Some(Instant::now() - Duration::from_secs(1));
        for _ in 0..3 {
            app.tick(&ctx, &mut host);
            app.edited_at = app.edited_at.map(|_| Instant::now() - Duration::from_secs(1));
        }
        assert!(host.errors.len() == 1 && host.errors[0].starts_with("Trip couldn't be saved"), "{:?}", host.errors);
        assert!(app.save().is_err() && app.edited_at.is_some(), "it still has to be saved");
        std::fs::remove_file(&projects).unwrap();
        app.tick(&ctx, &mut host);
        assert!(app.edited_at.is_none() && !app.unsaved);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_save_does_not_switch_projects_or_overwrite_recovery() {
        use canopy_ui::{Place, SpaceInfo};
        let root = std::env::temp_dir().join(format!("folio-switch-{}", super::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let projects = root.join("not-a-directory");
        std::fs::write(&projects, b"file").unwrap();
        let place = Place {
            space: Some(SpaceInfo {
                id: "test".into(),
                name: "test".into(),
                dir: root.clone(),
            }),
            projects_dir: projects,
            data_dir: root.join("data"),
            exports_dir: root.clone(),
        };
        let mut app = super::Folio::new(place);
        app.project.name = "Current work".into();
        let mut other = app.project.clone();
        other.name = "Other".into();
        assert!(app.open(other).is_err());
        assert_eq!(app.project.name, "Current work");
        assert_eq!(
            super::storage::load_recovery(&app.place, 0).unwrap().name,
            "Current work"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_new_project_saved_once_is_not_saved_twice_after_a_restart() {
        use canopy_ui::{CanopyApp, Place, SpaceInfo};
        let root = std::env::temp_dir().join(format!("folio-first-save-{}", super::new_id()));
        let place = Place {
            space: Some(SpaceInfo { id: "test".into(), name: "test".into(), dir: root.clone() }),
            projects_dir: root.join("projects"),
            data_dir: root.join("data"),
            exports_dir: root.clone(),
        };
        let mut app = super::Folio::new(place.clone());
        app.save().unwrap();
        // Started again, it picks up the same project, and saving it writes the same file.
        let mut again = super::Folio::new(place.clone());
        again.save().unwrap();
        assert_eq!(super::storage::list(&place).len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn image_paste_event_adds_a_layer() {
        use canopy_ui::{CanopyApp, Host, Place, SpaceInfo};
        struct TestHost;
        impl Host for TestHost {
            fn toast(&mut self, _: String) {}
            fn exported(&mut self, _: std::path::PathBuf) {}
        }
        let root = std::env::temp_dir().join(format!("folio-paste-{}", super::new_id()));
        let place = Place {
            space: Some(SpaceInfo {
                id: "test".into(),
                name: "test".into(),
                dir: root.clone(),
            }),
            projects_dir: root.clone(),
            data_dir: root.clone(),
            exports_dir: root.clone(),
        };
        let mut app = super::Folio::new(place);
        let ctx = egui::Context::default();
        canopy_ui::install(&ctx);
        let image = egui::ColorImage::new(
            [2, 2],
            vec![egui::Color32::from_rgba_unmultiplied(200, 50, 20, 128); 4],
        );
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            events: vec![egui::Event::PasteImage(std::sync::Arc::new(image))],
            focused: true,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| app.ui(ui, &mut TestHost));
        output.textures_delta.clear();
        let layer = app.project.slides[0]
            .layers
            .last()
            .expect("image paste adds a layer");
        assert_eq!(layer.kind, "image");
        assert!(
            layer
                .src
                .as_deref()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert!(app.edited_at.is_some());
    }

    #[test]
    fn received_image_uses_slide_coordinates_and_can_be_saved() {
        use canopy_ui::{CanopyApp, Host, Place, SharedFile, SpaceInfo};
        struct TestHost;
        impl Host for TestHost {
            fn toast(&mut self, _: String) {}
            fn exported(&mut self, _: std::path::PathBuf) {}
        }
        let root = std::env::temp_dir().join(format!("folio-drop-{}", super::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let place = Place {
            space: Some(SpaceInfo {
                id: "test".into(),
                name: "test".into(),
                dir: root.clone(),
            }),
            projects_dir: root.clone(),
            data_dir: root.clone(),
            exports_dir: root.clone(),
        };
        let file = root.join("image.png");
        image::RgbaImage::from_pixel(100, 100, image::Rgba([255, 0, 0, 255]))
            .save(&file)
            .unwrap();
        let mut app = super::Folio::new(place);
        app.slide_rect = Some(egui::Rect::from_min_size(
            egui::pos2(100.0, 50.0),
            egui::vec2(540.0, 675.0),
        ));
        let receipt = app.receive_at(
            vec![SharedFile::new(&file)],
            egui::pos2(250.0, 250.0),
            &mut TestHost,
        );
        assert_eq!(receipt.accepted, 1);
        let layer = app.project.slides[0].layers.last().unwrap();
        assert_eq!((layer.x, layer.y), (300.0, 400.0));
        assert_eq!(app.undo.len(), 1);
        assert!(app.edited_at.is_some());
        app.save().unwrap();
        assert!(super::storage::list(&app.place).len() > 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A 1920 × 1080 slide with a transparent background exported the way the toolbar's buttons do: PNG and WebP
    /// keep real alpha, JPG gets the slide's background color. `FOLIO_KEEP_EXPORTS=<dir>` writes the files there
    /// to look at.
    #[test]
    fn a_landscape_transparent_slide_exports_see_through() {
        use canopy_ui::{Host, Place, SpaceInfo};
        #[derive(Default)]
        struct TestHost(Vec<std::path::PathBuf>, Vec<String>);
        impl Host for TestHost {
            fn toast(&mut self, message: String) {
                self.1.push(message);
            }
            fn exported(&mut self, path: std::path::PathBuf) {
                self.0.push(path);
            }
        }
        let root = std::env::temp_dir().join(format!("folio-transparent-{}", super::new_id()));
        let kept = std::env::var_os("FOLIO_KEEP_EXPORTS").map(std::path::PathBuf::from);
        let place = Place {
            space: Some(SpaceInfo { id: "test".into(), name: "test".into(), dir: root.clone() }),
            projects_dir: root.join("projects"),
            data_dir: root.join("data"),
            exports_dir: kept.clone().unwrap_or_else(|| root.join("Files")),
        };
        let mut app = super::Folio::new(place);
        let mut project = super::Project { name: "Wide clear".into(), format: "landscape".into(), ..super::Project::starter(&mut super::new_id) };
        let mut blank = super::designs::slide("empty", &project, &mut super::new_id);
        blank.transparent = true;
        blank.layers.push(super::Layer { kind: "shape".into(), shape: Some("rect".into()), x: 760.0, y: 340.0, width: 400.0, height: 400.0, color: Some("#ff0000".into()), ..super::Layer::default() });
        let mut text = project.slides[1].clone();
        text.transparent = true;
        project.slides = vec![blank, text];
        assert_eq!(project.validate(), Ok(()));
        app.open(project).unwrap();

        let mut host = TestHost::default();
        for kind in super::render::Picture::ALL {
            app.export_as = kind;
            app.export(Some(0));
            finish_exports(&mut app, &mut host);
        }
        assert!(host.1.is_empty(), "{:?}", host.1);
        let [png, webp, jpg] = host.0.as_slice() else { panic!("{:?}", host.0) };
        for (path, ext) in [(png, "png"), (webp, "webp"), (jpg, "jpg")] {
            assert_eq!(path.extension().unwrap(), ext);
        }
        for path in [png, webp] {
            let picture = image::open(path).unwrap();
            assert!(picture.color().has_alpha(), "{path:?}");
            let picture = picture.to_rgba8();
            assert_eq!(picture.dimensions(), (1920, 1080));
            assert_eq!(picture.get_pixel(5, 5).0[3], 0, "the corner is see-through in {path:?}");
            assert_eq!(picture.get_pixel(960, 540).0, [255, 0, 0, 255], "the shape is solid in {path:?}");
        }
        let picture = image::open(jpg).unwrap();
        assert!(!picture.color().has_alpha());
        let picture = picture.to_rgb8();
        assert_eq!(picture.dimensions(), (1920, 1080));
        let corner = picture.get_pixel(5, 5).0;
        // The light theme's background, #fff2ed, give or take JPEG.
        assert!(corner.iter().zip([0xff, 0xf2, 0xed]).all(|(a, b)| (*a as i32 - b).abs() <= 3), "{corner:?}");

        // The carousel: a ZIP of numbered see-through PNGs, the template layout's included.
        app.export_as = super::render::Picture::Png;
        app.export(None);
        finish_exports(&mut app, &mut host);
        let zip_path = host.0.last().unwrap();
        assert_eq!(zip_path.extension().unwrap(), "zip");
        let mut zip = zip::ZipArchive::new(std::fs::File::open(zip_path).unwrap()).unwrap();
        assert_eq!(zip.len(), 2);
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut zip.by_name("02-Wide clear.png").unwrap(), &mut bytes).unwrap();
        let second = image::load_from_memory(&bytes).unwrap().to_rgba8();
        assert_eq!(second.dimensions(), (1920, 1080));
        assert_eq!(second.get_pixel(1900, 540).0[3], 0);
        assert!(second.pixels().any(|p| p.0[3] == 255), "the text is drawn");
        if kept.is_none() {
            std::fs::remove_dir_all(root).ok();
        }
    }

    /// StreamCuts' "Edit in Folio": a picture opens at its own size, Save writes the edited PNG (transparency kept)
    /// and hands it back with StreamCuts' reference, and sending the edited picture again reopens the same project.
    #[test]
    fn a_picture_sent_to_edit_comes_back_after_save() {
        use canopy_ui::{CanopyApp, Host, Place, SpaceInfo};
        #[derive(Default)]
        struct TestHost(Vec<String>, Vec<(String, String)>);
        impl Host for TestHost {
            fn toast(&mut self, message: String) {
                self.0.push(message);
            }
            fn exported(&mut self, _: std::path::PathBuf) {}
            fn open_in(&mut self, app: &str, document: &str) -> bool {
                self.1.push((app.into(), document.into()));
                true
            }
        }
        let root = std::env::temp_dir().join(format!("folio-edit-picture-{}", super::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let place = Place {
            space: Some(SpaceInfo { id: "test".into(), name: "test".into(), dir: root.clone() }),
            projects_dir: root.join("Folio"),
            data_dir: root.join("data"),
            exports_dir: root.join("Files"),
        };
        // A 640 x 360 frame, see-through on its left half.
        let picture = root.join("frame at 0m05s.png");
        let mut frame = image::RgbaImage::from_pixel(640, 360, image::Rgba([0, 0, 255, 255]));
        for (x, _, p) in frame.enumerate_pixels_mut() {
            if x < 320 {
                *p = image::Rgba([0, 0, 0, 0]);
            }
        }
        frame.save(&picture).unwrap();
        let request = |path: &std::path::Path| {
            let request = super::PictureRequest { path: path.to_string_lossy().into_owned(), app: "streamcuts".into(), reply: "{\"media\":\"m1\"}".into() };
            format!("{}{}", super::EDIT_PICTURE, serde_json::to_string(&request).unwrap())
        };
        let mut app = super::Folio::new(place);
        let mut host = TestHost::default();
        app.open_document(&request(&picture), &mut host);
        assert_eq!((app.project.format.as_str(), app.project.width(), app.project.height()), ("custom", 640.0, 360.0), "{:?}", host.0);
        assert_eq!(app.project.slides.len(), 1);
        assert!(app.project.slides[0].transparent);
        // An edit: a white bar across the middle.
        app.project.slides[0].layers.push(super::Layer { kind: "shape".into(), shape: Some("rect".into()), x: 0.0, y: 170.0, width: 640.0, height: 20.0, color: Some("#ffffff".into()), ..super::Layer::default() });
        app.save().unwrap();
        let said = app.give_back(&mut host).unwrap().unwrap();
        assert!(said.contains("sent it back to StreamCuts"), "{said}");
        let (to, document) = host.1.last().unwrap().clone();
        assert_eq!(to, "streamcuts");
        let back: super::EditedPicture = serde_json::from_str(document.strip_prefix(super::EDITED_PICTURE).unwrap()).unwrap();
        assert_eq!(back.reply, "{\"media\":\"m1\"}");
        let output = std::path::PathBuf::from(&back.path);
        assert_eq!(output.file_name().unwrap(), "frame at 0m05s (edited).png");
        assert!(picture.is_file(), "the original is left alone");
        let edited = image::open(&output).unwrap().to_rgba8();
        assert_eq!(edited.dimensions(), (640, 360));
        assert_eq!(edited.get_pixel(100, 50).0[3], 0, "still see-through where the picture was");
        assert_eq!(edited.get_pixel(500, 50).0, [0, 0, 255, 255]);
        assert_eq!(edited.get_pixel(500, 180).0, [255, 255, 255, 255], "with the edit");
        // Saving again writes the same file.
        app.give_back(&mut host).unwrap();
        assert_eq!(host.1.len(), 2);
        assert!(host.1[1].1.contains("(edited).png"));
        assert!(!root.join("Files").join("frame at 0m05s (edited) (2).png").exists());
        // Another project, then the edited picture sent again: the same project, its bar still an element.
        app.open(super::Project::starter(&mut super::new_id)).unwrap();
        app.open_document(&request(&output), &mut host);
        assert_eq!(app.project.slides[0].layers.len(), 2, "{:?}", host.0);
        assert_eq!(app.project.picture_edit.as_ref().unwrap().output.as_deref(), Some(back.path.as_str()));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn the_transparent_story_preset_is_a_clear_1080_by_1920_canvas() {
        let project = super::new_design("story", true);
        assert_eq!(project.validate(), Ok(()));
        assert_eq!((project.width(), project.height()), (1080.0, 1920.0));
        assert!(project.slides.len() == 1 && project.slides[0].transparent);
        let png = super::render::png(&project, 0, &mut super::Pictures::default()).unwrap();
        let picture = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(picture.dimensions(), (1080, 1920));
        assert!(picture.pixels().all(|p| p.0[3] == 0), "nothing on it, so every pixel is see-through");
        // The plain blank presets keep their background.
        assert!(!super::new_design("landscape", false).slides[0].transparent);
    }

    #[test]
    fn ids_name_files_apart() {
        let ids: Vec<String> = (0..1000).map(|_| super::new_id()).collect();
        let prefixes: std::collections::HashSet<&str> = ids.iter().map(|id| &id[..12]).collect();
        assert_eq!(prefixes.len(), ids.len());
    }
}
