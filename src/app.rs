//! The egui application shell: window layout, menus, and session state.
//!
//! This module wires the UI together and owns the active session, cached
//! translations, and background workers. The page canvas is delegated to
//! `junk-libs-egui-docview` ([`DocView`]), with translations painted over it by
//! [`crate::viewer::TranslationOverlay`]. Menu/toolbar clicks are collected as an
//! [`Action`] and executed after the panels render.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};

use anyhow::Result;
use junk_libs_egui_docview::{DocView, ViewState};
use junk_libs_platen::reading_order::Direction;

use crate::cache::{self, TranslationCache};
use crate::config::{Backend, Language, Settings};
use crate::desktop::OpenRequests;
use crate::document::{Document, RegionId};
use crate::export;
use crate::ocr;
use crate::project;
use crate::secrets::Secrets;
use crate::translate::{
    GeminiVision, NoTextInRegion, TesseractText, TextApi, TranslationRequest, Translator,
};
use crate::translation::{Justify, RegionStyle, Rotate, SourceMethod, Translated};
use crate::viewer::TranslationOverlay;

impl SourceMethod {
    fn label(self) -> &'static str {
        match self {
            SourceMethod::TextLayer => "PDF text layer",
            SourceMethod::Ocr => "OCR",
            SourceMethod::ImageOnly => "image (vision)",
        }
    }

    fn color(self) -> egui::Color32 {
        match self {
            SourceMethod::TextLayer => egui::Color32::from_rgb(0x4c, 0xaf, 0x50),
            SourceMethod::Ocr => egui::Color32::from_rgb(0x4e, 0x9a, 0xff),
            SourceMethod::ImageOnly => egui::Color32::GRAY,
        }
    }
}

/// An in-flight translation running on the background translation worker.
struct Pending {
    region: RegionId,
    rect: [f32; 4],
    retranslate: bool,
    rx: mpsc::Receiver<Result<Translated>>,
}

struct TranslationJob {
    input: junk_libs_egui_pdfdoc::RegionInput,
    translator: Result<Box<dyn Translator + Send>>,
    settings: Settings,
    bypass_cache: bool,
    cache: Arc<Mutex<TranslationCache>>,
    tx: mpsc::Sender<Result<Translated>>,
    repaint: egui::Context,
}

enum Loaded {
    Document(Document),
    Project(Box<project::Project>, Document, Option<String>),
}

struct Loading {
    path: PathBuf,
    rx: mpsc::Receiver<Result<Loaded>>,
}

/// A menu/toolbar/shortcut action, executed after the panels render.
enum Action {
    Open(OpenTarget),
    SaveProject,
    SaveProjectAs,
    Export,
    Quit,
    Translate,
    TranslateAll,
    DeleteSelected,
    ClearTranslations,
    ToggleSettings,
}

enum OpenTarget {
    DocumentDialog,
    ProjectDialog,
    Path(PathBuf),
}

/// State tied to the currently open document or project.
struct Session {
    document: Document,
    source_path: PathBuf,
    project_path: Option<PathBuf>,
    dirty: bool,
    current_page: usize,
    selected: Option<RegionId>,
    results: HashMap<RegionId, Translated>,
    /// Cached spatial text extraction for the currently selected untranslated
    /// region so we don't re-run reading-order reconstruction at 60 FPS.
    selected_text_cache: Option<(RegionId, [f32; 4], Direction, String)>,
}

impl Session {
    fn new(document: Document, source_path: PathBuf) -> Self {
        Self {
            document,
            source_path,
            project_path: None,
            dirty: false,
            current_page: 0,
            selected: None,
            results: HashMap::new(),
            selected_text_cache: None,
        }
    }

    /// Whether changing a project-level setting should mark this session dirty.
    /// Avoids prompting to save a project when the user only opened a file to view it.
    fn has_project_content(&self) -> bool {
        self.project_path.is_some() || !self.document.regions.is_empty() || !self.results.is_empty()
    }

    fn selected_region_text(&mut self, id: RegionId, direction: Direction) -> &str {
        let rect = self
            .document
            .regions
            .iter()
            .find(|r| r.id == id)
            .map(|r| rect_signature(r.rect));
        let Some(rect) = rect else {
            return "";
        };
        let cache_valid = self
            .selected_text_cache
            .as_ref()
            .is_some_and(|(cid, crect, cdir, _)| {
                *cid == id && *crect == rect && *cdir == direction
            });
        if !cache_valid {
            let text = self.document.region_text_with_direction(id, direction);
            self.selected_text_cache = Some((id, rect, direction, text));
        }
        self.selected_text_cache
            .as_ref()
            .map(|(_, _, _, t)| t.as_str())
            .unwrap_or("")
    }
}

#[derive(Default)]
struct Workers {
    pending: Option<Pending>,
    loading: Option<Loading>,
    exporting: Option<mpsc::Receiver<Result<()>>>,
    queue: VecDeque<RegionId>,
    /// True while a `Translate all` batch is in progress, including its final
    /// in-flight region after `queue` has drained.
    batch_active: bool,
    /// Number of empty (`NoTextInRegion`) regions skipped during the current batch.
    batch_skipped: usize,
    /// Persistent lazy background thread for translations so batch runs neither
    /// spawn a thread per region nor reload Tesseract `.traineddata` per region.
    translation_tx: Option<mpsc::Sender<TranslationJob>>,
}

impl Workers {
    fn has_active_work(&self) -> bool {
        self.pending.is_some() || self.exporting.is_some() || !self.queue.is_empty()
    }

    fn clear_translation_work(&mut self) {
        if self.pending.is_some() {
            // Detach a busy worker thread so an abandoned HTTP call cannot
            // head-of-line block the user's next translation.
            self.translation_tx = None;
        }
        self.pending = None;
        self.queue.clear();
        self.batch_active = false;
        self.batch_skipped = 0;
    }

    fn send_translation(&mut self, job: TranslationJob) {
        let tx = self
            .translation_tx
            .get_or_insert_with(spawn_translation_worker);
        if let Err(mpsc::SendError(job)) = tx.send(job) {
            let fresh = spawn_translation_worker();
            let _ = fresh.send(job);
            self.translation_tx = Some(fresh);
        }
    }
}

fn spawn_translation_worker() -> mpsc::Sender<TranslationJob> {
    let (tx, rx) = mpsc::channel::<TranslationJob>();
    std::thread::spawn(move || {
        while let Ok(job) = rx.recv() {
            let outcome = job
                .input
                .resolve_with_direction(2.0, job.settings.reading_direction)
                .and_then(|(crop, text)| {
                    let text_layer = (!text.trim().is_empty()).then_some(text);
                    run_translation(
                        job.translator,
                        crop,
                        text_layer,
                        job.settings,
                        job.bypass_cache,
                        job.cache,
                    )
                });
            let _ = job.tx.send(outcome);
            job.repaint.request_repaint();
        }
    });
    tx
}

fn protect_session(
    action: Option<Action>,
    has_unsaved_work: bool,
    confirmation: &mut Option<Action>,
) -> Option<Action> {
    if has_unsaved_work && matches!(action, Some(Action::Open(_) | Action::Quit)) {
        *confirmation = action;
        None
    } else {
        action
    }
}

pub struct App {
    open_requests: OpenRequests,
    /// Session-changing action awaiting an explicit discard decision.
    confirmation: Option<Action>,
    /// Global user defaults persisted in `settings.json` (never clobbered by opening `.expj`).
    global_settings: Settings,
    /// Path override for `global_settings` persistence (used in tests; `None` uses platform dir).
    settings_path_override: Option<PathBuf>,
    /// Active session settings (initialized from `global_settings` or the opened `.expj`).
    settings: Settings,
    session: Option<Session>,
    /// Persistent cache so repeat translations are free. Shared with the worker.
    cache: Arc<Mutex<TranslationCache>>,
    workers: Workers,
    /// Startup `settings.json` load warning; kept independent from `error` and
    /// `secrets_warning` so each clears only when its own store saves cleanly.
    settings_warning: Option<String>,
    /// Startup `secrets.json` load warning.
    secrets_warning: Option<String>,
    error: Option<String>,
    doc_view: DocView,
    view_state: ViewState,
    overlay: TranslationOverlay,
    show_translations: bool,
    secrets: Secrets,
    show_settings: bool,
    api_key_input: String,
    title: String,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, open_requests: OpenRequests) -> Self {
        crate::fonts::install(&cc.egui_ctx);
        let repaint = cc.egui_ctx.clone();
        open_requests.set_waker(Arc::new(move || repaint.request_repaint()));

        let (mut global_settings, settings_warning) = Settings::load();
        global_settings.context.clear();
        let (secrets, secrets_warning) = Secrets::load();

        Self {
            open_requests,
            confirmation: None,
            settings: global_settings.clone(),
            global_settings,
            settings_path_override: None,
            session: None,
            cache: Arc::new(Mutex::new(TranslationCache::load())),
            workers: Workers::default(),
            settings_warning,
            secrets_warning,
            error: None,
            doc_view: DocView::default(),
            view_state: ViewState::default(),
            overlay: TranslationOverlay::default(),
            show_translations: true,
            secrets,
            show_settings: false,
            api_key_input: String::new(),
            title: String::new(),
        }
    }

    fn has_unsaved_work(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.dirty) || self.workers.has_active_work()
    }

    fn persist_global_settings(&mut self) {
        self.global_settings.context.clear();
        let res = match &self.settings_path_override {
            Some(path) => self.global_settings.save_to(path),
            None => self.global_settings.save(),
        };
        match res {
            Ok(()) => self.settings_warning = None,
            Err(e) => self.error = Some(format!("Saving settings: {e:#}")),
        }
    }

    fn poll_workers(&mut self, ctx: &egui::Context) {
        if let Some(rx) = self.workers.exporting.as_ref() {
            match rx.try_recv() {
                Ok(result) => {
                    self.error = result.err().map(|e| format!("Exporting PDF: {e:#}"));
                    self.workers.exporting = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.error = Some("PDF export worker stopped".into());
                    self.workers.exporting = None;
                }
            }
        }

        let load_result = self
            .workers
            .loading
            .as_ref()
            .and_then(|load| match load.rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err(anyhow::anyhow!("document loader stopped")))
                }
            });
        if let Some(result) = load_result {
            let path = self.workers.loading.take().expect("load job present").path;
            match result {
                Ok(Loaded::Document(doc)) => {
                    let open_warning = doc.open_warning().map(str::to_owned);
                    self.session = Some(Session::new(doc, path));
                    self.settings = self.global_settings.clone();
                    self.settings.context.clear();
                    self.confirmation = None;
                    self.error = open_warning;
                    self.workers.clear_translation_work();
                    self.doc_view.invalidate_document();
                    self.view_state = ViewState::default();
                    self.overlay.reset();
                }
                Ok(Loaded::Project(proj, doc, warning)) => {
                    let current_page = proj.current_page.min(doc.pages.len().saturating_sub(1));
                    let doc_warning = doc.open_warning().map(str::to_owned);
                    let combined_warning = match (warning, doc_warning) {
                        (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
                        (Some(w), None) | (None, Some(w)) => Some(w),
                        (None, None) => None,
                    };
                    self.settings = proj.settings();
                    let mut session = Session::new(doc, proj.source_path);
                    session.project_path = Some(path);
                    session.current_page = current_page;
                    session.results = proj.results;
                    self.session = Some(session);
                    self.confirmation = None;
                    self.error = combined_warning;
                    self.workers.clear_translation_work();
                    self.doc_view.invalidate_document();
                    self.view_state = ViewState::default();
                    self.overlay.reset();
                }
                Err(e) => self.error = Some(format!("Opening document: {e:#}")),
            }
        }

        if let Some(session) = self.session.as_mut() {
            if let Err(e) = session.document.poll_render() {
                self.error = Some(format!("Rendering page: {e:#}"));
            }
            if session.document.is_rendering() {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
        }

        let mut clear_pending = false;
        if let Some(p) = self.workers.pending.as_mut() {
            match p.rx.try_recv() {
                Ok(Ok(mut translated)) => {
                    let doc = self.session.as_ref().map(|s| &s.document);
                    if !pending_is_current(p, &translated, doc, &self.settings) {
                        self.error = Some(
                            "Region or relevant translation settings changed; \
                             discarded the stale result."
                                .into(),
                        );
                        self.workers.queue.clear();
                        self.workers.batch_active = false;
                        self.workers.batch_skipped = 0;
                        clear_pending = true;
                    } else if let Some(session) = self.session.as_mut() {
                        if let Some(prev) = session.results.get(&p.region) {
                            translated.style = prev.style.clone();
                            // Explicit Re-translate replaces any stale manual text edit so
                            // the freshly paid translation is immediately visible.
                            if p.retranslate {
                                translated.style.text = None;
                            }
                        }
                        session.results.insert(p.region, translated);
                        session.dirty = true;
                        if self.workers.queue.is_empty() {
                            self.workers.batch_active = false;
                        }
                        clear_pending = true;
                    }
                }
                Ok(Err(e)) => {
                    let is_empty_region = e.downcast_ref::<NoTextInRegion>().is_some();
                    if is_empty_region && self.workers.batch_active {
                        self.workers.batch_skipped += 1;
                        let n = self.workers.batch_skipped;
                        let plural = if n == 1 { "" } else { "s" };
                        self.error = Some(format!(
                            "Skipped {n} empty region{plural} with no detectable text."
                        ));
                        if self.workers.queue.is_empty() {
                            self.workers.batch_active = false;
                        }
                    } else {
                        self.error = Some(format!("{e:#}"));
                        self.workers.queue.clear();
                        self.workers.batch_active = false;
                        self.workers.batch_skipped = 0;
                    }
                    clear_pending = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.error = Some("translation worker stopped unexpectedly".to_string());
                    self.workers.queue.clear();
                    self.workers.batch_active = false;
                    self.workers.batch_skipped = 0;
                    clear_pending = true;
                }
            }
        }
        if clear_pending {
            self.workers.pending = None;
        }
    }

    fn show_topbar(&self, ui: &mut egui::Ui) -> Option<Action> {
        let mut action = None;
        let has_session = self.session.is_some();
        egui::Panel::top("topbar").show_inside(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                ui.menu_button("File", |ui| {
                    if ui.button("Open document…").clicked() {
                        action = Some(Action::Open(OpenTarget::DocumentDialog));
                        ui.close();
                    }
                    if ui.button("Open project…").clicked() {
                        action = Some(Action::Open(OpenTarget::ProjectDialog));
                        ui.close();
                    }
                    ui.separator();
                    if ui
                        .add_enabled(has_session, egui::Button::new("Save project"))
                        .clicked()
                    {
                        action = Some(Action::SaveProject);
                        ui.close();
                    }
                    if ui
                        .add_enabled(has_session, egui::Button::new("Save project as…"))
                        .clicked()
                    {
                        action = Some(Action::SaveProjectAs);
                        ui.close();
                    }
                    ui.separator();
                    if ui
                        .add_enabled(
                            has_session && self.workers.exporting.is_none(),
                            egui::Button::new("Export translated…"),
                        )
                        .clicked()
                    {
                        action = Some(Action::Export);
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Quit").clicked() {
                        action = Some(Action::Quit);
                        ui.close();
                    }
                });
                ui.menu_button("Edit", |ui| {
                    let untranslated = self
                        .session
                        .as_ref()
                        .map(|s| {
                            s.document
                                .regions
                                .iter()
                                .filter(|r| {
                                    !s.results
                                        .get(&r.id)
                                        .is_some_and(|t| t.is_current(&self.settings))
                                })
                                .count()
                        })
                        .unwrap_or(0);
                    if ui
                        .add_enabled(
                            untranslated > 0 && self.workers.pending.is_none(),
                            egui::Button::new(format!("Translate all ({untranslated})")),
                        )
                        .clicked()
                    {
                        action = Some(Action::TranslateAll);
                        ui.close();
                    }
                    let has_selected = self.session.as_ref().is_some_and(|s| s.selected.is_some());
                    if ui
                        .add_enabled(has_selected, egui::Button::new("Delete selected region"))
                        .clicked()
                    {
                        action = Some(Action::DeleteSelected);
                        ui.close();
                    }
                    let has_results = self.session.as_ref().is_some_and(|s| !s.results.is_empty());
                    if ui
                        .add_enabled(has_results, egui::Button::new("Clear translations"))
                        .clicked()
                    {
                        action = Some(Action::ClearTranslations);
                        ui.close();
                    }
                });
                if ui.button("Settings").clicked() {
                    action = Some(Action::ToggleSettings);
                }
            });
        });
        action
    }

    fn show_info_panel(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        let mut action = None;
        egui::Panel::right("info").show_inside(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                self.show_status_and_languages(ui);
                ui.separator();
                action = self.show_region_section(ui);
            });
        });
        action
    }

    fn show_status_and_languages(&mut self, ui: &mut egui::Ui) {
        if self.workers.pending.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Translating…");
            });
        }
        if self.workers.exporting.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Exporting PDF…");
            });
        }
        if let Some(warn) = self.settings_warning.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(egui::Color32::YELLOW, &warn);
                if ui.small_button("Dismiss").clicked() {
                    self.settings_warning = None;
                }
            });
        }
        if let Some(warn) = self.secrets_warning.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(egui::Color32::YELLOW, &warn);
                if ui.small_button("Dismiss").clicked() {
                    self.secrets_warning = None;
                }
            });
        }
        if let Some(err) = &self.error {
            ui.colored_label(egui::Color32::RED, err.as_str());
        }

        ui.heading("Languages");
        let mut save_global = false;

        let src_name = Language::name_for_ocr(&self.settings.source_lang).to_owned();
        if language_combo(
            ui,
            "Source (OCR)",
            "src_lang",
            &mut self.settings.source_lang,
            &src_name,
            |l| l.ocr,
        ) {
            self.global_settings.source_lang = self.settings.source_lang.clone();
            save_global = true;
        }

        ui.horizontal(|ui| {
            ui.label("PDF reading order");
            let previous = self.settings.reading_direction;
            egui::ComboBox::from_id_salt("reading_direction")
                .selected_text(direction_label(previous))
                .show_ui(ui, |ui| {
                    for direction in [
                        Direction::Auto,
                        Direction::LeftToRight,
                        Direction::RightToLeft,
                        Direction::VerticalRightToLeft,
                    ] {
                        ui.selectable_value(
                            &mut self.settings.reading_direction,
                            direction,
                            direction_label(direction),
                        );
                    }
                });
            if previous != self.settings.reading_direction {
                self.global_settings.reading_direction = self.settings.reading_direction;
                save_global = true;
            }
        });

        let tgt_name = Language::name_for_iso(&self.settings.target_lang).to_owned();
        if language_combo(
            ui,
            "Target",
            "tgt_lang",
            &mut self.settings.target_lang,
            &tgt_name,
            |l| l.iso,
        ) {
            self.global_settings.target_lang = self.settings.target_lang.clone();
            save_global = true;
        }

        if save_global {
            self.persist_global_settings();
            if let Some(session) = self.session.as_mut()
                && session.has_project_content()
            {
                session.dirty = true;
            }
        }

        ui.separator();
        ui.collapsing("Document context / terminology", |ui| {
            ui.small(
                "Used by Gemini and DeepL. Include the document type, \
                 intended tone, or terms to preserve.",
            );
            let has_session = self.session.is_some();
            ui.add_enabled_ui(has_session, |ui| {
                let edit = egui::TextEdit::multiline(&mut self.settings.context)
                    .desired_rows(3)
                    .hint_text(if has_session {
                        "e.g. Municipal residence certificate; preserve personal names"
                    } else {
                        "Open a document first to set document context"
                    });
                if ui.add(edit).changed()
                    && let Some(session) = self.session.as_mut()
                {
                    session.dirty = true;
                }
            });
        });
    }

    fn show_region_section(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        ui.heading("Region");
        let can_translate = self.session.is_some() && self.workers.pending.is_none();
        let selected = self.session.as_ref().and_then(|s| s.selected);
        let translating = self.workers.pending.as_ref().map(|p| p.region) == selected
            && self.workers.pending.is_some();

        let Some(session) = self.session.as_mut() else {
            ui.label("Drag on the page to draw a region, or click one to select it.");
            return None;
        };

        let Some(id) = session.selected else {
            ui.label("Drag on the page to draw a region, or click one to select it.");
            return None;
        };

        if session.results.contains_key(&id) {
            return show_translated_region(ui, session, &self.settings, id, can_translate);
        }

        if translating {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Translating…");
            });
            return None;
        }

        let reg_info = session
            .document
            .regions
            .iter()
            .find(|r| r.id == id)
            .map(|r| (r.page, r.rect));
        let (page, rect) = reg_info?;

        let text = session.selected_region_text(id, self.settings.reading_direction);
        let uses_ocr =
            ocr::is_available() && matches!(self.settings.backend, Backend::TesseractText { .. });
        if !text.trim().is_empty() {
            badge(ui, SourceMethod::TextLayer);
            ui.separator();
            ui.label("Detected text (sent as the source)");
            ui.monospace(text);
        } else if uses_ocr {
            badge(ui, SourceMethod::Ocr);
            ui.separator();
            ui.label("No text layer — the region image will be OCR'd locally when you translate.");
        } else {
            badge(ui, SourceMethod::ImageOnly);
            ui.separator();
            let note = if matches!(self.settings.backend, Backend::GeminiVision { .. }) {
                "No text layer — the region image is sent directly to the vision model."
            } else {
                "No text layer — install Tesseract (libtesseract + language data) to OCR locally, \
                 or switch to Gemini (vision)."
            };
            ui.label(note);
        }

        ui.add_space(6.0);
        let action = ui
            .add_enabled(can_translate, egui::Button::new("Translate"))
            .clicked()
            .then_some(Action::Translate);

        ui.separator();
        ui.monospace(format!("page {}", page + 1));
        ui.monospace(format!("x {:.0}  y {:.0} pt", rect.x, rect.y));
        ui.monospace(format!("w {:.0}  h {:.0} pt", rect.w, rect.h));
        action
    }

    fn show_central_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::CentralPanel::default().show_inside(ui, |ui| {
            let Some(session) = self.session.as_mut() else {
                ui.centered_and_justified(|ui| {
                    ui.label("Open a PDF or image to begin.");
                });
                return;
            };

            let is_pdf = session.document.is_pdf();
            let mut frame = self
                .overlay
                .frame(&session.results, self.show_translations, is_pdf);
            self.view_state.page_index = session.current_page;
            let has_results = !session.results.is_empty();
            let show_translations = &mut self.show_translations;
            let output = self.doc_view.show(
                ui,
                &mut session.document,
                &mut self.view_state,
                &mut session.selected,
                &mut frame,
                |ui| {
                    ui.separator();
                    ui.add_enabled_ui(has_results, |ui| {
                        if ui
                            .selectable_label(*show_translations, "Translations")
                            .on_hover_text(
                                "Overlay translated text on the page (preview of the export)",
                            )
                            .clicked()
                        {
                            *show_translations = !*show_translations;
                        }
                    });
                },
            );

            if output.edited {
                session.document.clamp_regions();
                session.selected_text_cache = None;
                let doc = &session.document;
                session
                    .results
                    .retain(|id, _| doc.regions.iter().any(|r| r.id == *id));
                session.dirty = true;
            }
            if session.document.is_rendering() {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
            let page_index = self.view_state.page_index;
            let doc = &session.document;
            self.overlay.prune(&session.results, |id| {
                doc.regions
                    .iter()
                    .any(|r| r.id == id && r.page == page_index)
            });
            session.current_page = page_index;
        });
    }

    fn show_settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings || self.workers.loading.is_some() {
            return;
        }
        let before = self.settings.backend.clone();
        let mut save_backend = false;
        egui::Window::new("Settings")
            .open(&mut self.show_settings)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label("Translation provider");
                egui::ComboBox::from_id_salt("provider")
                    .selected_text(self.settings.backend.provider_label())
                    .show_ui(ui, |ui| {
                        let is_gemini =
                            matches!(self.settings.backend, Backend::GeminiVision { .. });
                        if ui.selectable_label(is_gemini, "Gemini (vision)").clicked() && !is_gemini
                        {
                            self.settings.backend = Backend::default();
                            save_backend = true;
                        }
                        for (label, api, ready) in [
                            ("Google Translate", TextApi::Google, true),
                            ("DeepL", TextApi::DeepL, true),
                            ("Kagi", TextApi::Kagi, false),
                        ] {
                            let sel = matches!(
                                &self.settings.backend,
                                Backend::TesseractText { api: a } if *a == api
                            );
                            let text = if ready {
                                label.to_string()
                            } else {
                                format!("{label} (coming soon)")
                            };
                            let resp = ui.add_enabled(ready, egui::Button::selectable(sel, text));
                            if resp.clicked() && !sel {
                                self.settings.backend = Backend::TesseractText { api };
                                save_backend = true;
                            }
                        }
                    });

                if let Backend::GeminiVision { model } = &mut self.settings.backend {
                    ui.horizontal(|ui| {
                        ui.label("Model");
                        if ui
                            .add(
                                egui::TextEdit::singleline(model)
                                    .hint_text("gemini-3.5-flash-lite"),
                            )
                            .changed()
                        {
                            save_backend = true;
                        }
                    });
                }

                ui.separator();
                let provider = self.settings.backend.secret_id();
                ui.label(format!(
                    "API key — {}",
                    self.settings.backend.provider_label()
                ));
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.api_key_input)
                            .password(true)
                            .desired_width(240.0)
                            .hint_text("paste API key"),
                    );
                    if ui
                        .add_enabled(
                            !self.api_key_input.trim().is_empty(),
                            egui::Button::new("Save"),
                        )
                        .clicked()
                    {
                        match self.secrets.set(provider, self.api_key_input.clone()) {
                            Ok(()) => {
                                self.api_key_input.clear();
                                self.secrets_warning = None;
                                self.error = None;
                            }
                            Err(e) => self.error = Some(format!("Saving API key: {e:#}")),
                        }
                    }
                    if self.secrets.get(provider).is_some() && ui.button("Clear").clicked() {
                        match self.secrets.clear(provider) {
                            Ok(()) => {
                                self.api_key_input.clear();
                                self.secrets_warning = None;
                                self.error = None;
                            }
                            Err(e) => self.error = Some(format!("Clearing API key: {e:#}")),
                        }
                    }
                });
                if self.secrets.get(provider).is_some() {
                    ui.colored_label(
                        egui::Color32::from_rgb(0x4c, 0xaf, 0x50),
                        "✓ a key is saved",
                    );
                } else {
                    ui.colored_label(egui::Color32::GRAY, "no key saved yet");
                }
                if std::env::var("EXPAT_JUNK_API_KEY").is_ok_and(|v| !v.trim().is_empty()) {
                    ui.colored_label(
                        egui::Color32::from_rgb(0xff, 0xa5, 0x00),
                        "EXPAT_JUNK_API_KEY is set and overrides saved keys",
                    );
                }
                ui.separator();
                #[cfg(unix)]
                let storage_note =
                    "Keys are stored in secrets.json in your config dir (owner-only), not in git.";
                #[cfg(not(unix))]
                let storage_note =
                    "Keys are stored locally in secrets.json in your config dir, not in git.";
                ui.small(storage_note);
            });

        if self.settings.backend != before {
            self.api_key_input.clear();
            if let Some(session) = self.session.as_mut()
                && session.has_project_content()
            {
                session.dirty = true;
            }
        }
        if save_backend {
            self.global_settings.backend = self.settings.backend.clone();
            self.persist_global_settings();
        }
    }

    fn execute_action(&mut self, action: Action, ctx: &egui::Context) {
        match action {
            Action::Open(target) => {
                let path = match target {
                    OpenTarget::DocumentDialog => rfd::FileDialog::new()
                        .add_filter("Documents", &["pdf", "png", "jpg", "jpeg", "webp", "tiff"])
                        .pick_file(),
                    OpenTarget::ProjectDialog => rfd::FileDialog::new()
                        .add_filter("expat-junk project", &[project::EXTENSION])
                        .pick_file(),
                    OpenTarget::Path(path) => Some(path),
                };
                if let Some(path) = path {
                    self.workers.clear_translation_work();
                    // Keep `self.workers.exporting` alive: it operates on its own
                    // snapshot and should still report any write failure when done.
                    self.workers.loading = Some(start_loading(path, ctx));
                }
            }
            Action::SaveProject => self.save_project(false),
            Action::SaveProjectAs => self.save_project(true),
            Action::Export => self.start_export(ctx),
            Action::Quit => {
                self.workers.clear_translation_work();
                self.workers.exporting = None;
                if let Some(session) = self.session.as_mut() {
                    session.dirty = false;
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Action::Translate => {
                if let Some(session) = self.session.as_ref()
                    && let Some(id) = session.selected
                {
                    let retranslate = session.results.contains_key(&id);
                    self.workers.batch_active = false;
                    self.workers.batch_skipped = 0;
                    self.start_translation(id, retranslate, true, ctx);
                }
            }
            Action::TranslateAll => {
                self.workers.queue.clear();
                self.workers.batch_skipped = 0;
                self.error = None;
                if let Some(session) = self.session.as_ref() {
                    for r in &session.document.regions {
                        if !session
                            .results
                            .get(&r.id)
                            .is_some_and(|t| t.is_current(&self.settings))
                        {
                            self.workers.queue.push_back(r.id);
                        }
                    }
                }
                self.workers.batch_active = !self.workers.queue.is_empty();
            }
            Action::DeleteSelected => {
                if let Some(session) = self.session.as_mut()
                    && let Some(id) = session.selected
                {
                    session.document.remove_region(id);
                    session.results.remove(&id);
                    session.selected_text_cache = None;
                    self.workers.queue.retain(|queued| *queued != id);
                    if self
                        .workers
                        .pending
                        .as_ref()
                        .is_some_and(|p| p.region == id)
                    {
                        self.workers.pending = None;
                        self.workers.translation_tx = None;
                    }
                    session.selected = None;
                    session.dirty = true;
                }
            }
            Action::ClearTranslations => {
                if let Some(session) = self.session.as_mut() {
                    session.dirty |= !session.results.is_empty();
                    session.results.clear();
                }
                self.workers.clear_translation_work();
            }
            Action::ToggleSettings => self.show_settings = !self.show_settings,
        }
    }

    fn save_project(&mut self, force_dialog: bool) {
        let Some(session) = self.session.as_mut() else {
            self.error = Some("open a document before saving a project".to_string());
            return;
        };

        let target = if !force_dialog && session.project_path.is_some() {
            session.project_path.clone()
        } else {
            let default = session
                .source_path
                .file_stem()
                .map(|s| format!("{}.{}", s.to_string_lossy(), project::EXTENSION))
                .unwrap_or_else(|| format!("untitled.{}", project::EXTENSION));
            rfd::FileDialog::new()
                .add_filter("expat-junk project", &[project::EXTENSION])
                .set_file_name(default)
                .save_file()
        };
        let Some(mut path) = target else {
            return;
        };
        if path.extension().is_none() {
            path.set_extension(project::EXTENSION);
        }
        if export::same_file(&path, &session.source_path) {
            self.error = Some("Project destination must differ from the source document.".into());
            return;
        }

        let proj = project::build(
            session.source_path.clone(),
            session.current_page,
            &self.settings,
            &session.document,
            session.results.clone(),
        );
        match proj.save(&path) {
            Ok(()) => {
                session.project_path = Some(path);
                session.dirty = false;
                self.error = None;
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn start_export(&mut self, ctx: &egui::Context) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        if self.workers.exporting.is_some() {
            return;
        }
        let default = session
            .source_path
            .file_stem()
            .map(|s| format!("{}-translated.pdf", s.to_string_lossy()))
            .unwrap_or_else(|| "translated.pdf".to_string());
        let Some(mut path) = rfd::FileDialog::new()
            .add_filter("PDF", &["pdf"])
            .set_file_name(default)
            .save_file()
        else {
            return;
        };
        if path.extension().is_none() {
            path.set_extension("pdf");
        }
        let snapshot = session.document.snapshot();
        let results = session.results.clone();
        let src = session.source_path.clone();
        let (tx, rx) = mpsc::channel();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(export::export(&snapshot, &src, &results, &path));
            repaint.request_repaint();
        });
        self.workers.exporting = Some(rx);
    }

    fn start_translation(
        &mut self,
        id: RegionId,
        bypass_cache: bool,
        clear_error: bool,
        ctx: &egui::Context,
    ) {
        if self.workers.pending.is_some() {
            return;
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let Some(region) = session.document.regions.iter().find(|r| r.id == id) else {
            return;
        };
        let rect = rect_signature(region.rect);
        let input = match session.document.region_input(id) {
            Ok(input) => input,
            Err(e) => {
                self.error = Some(format!("{e:#}"));
                return;
            }
        };
        // A cached result remains available offline, without a configured key.
        let translator = build_translator(&self.settings, &self.secrets);
        let (tx, rx) = mpsc::channel();
        self.workers.send_translation(TranslationJob {
            input,
            translator,
            settings: self.settings.clone(),
            bypass_cache,
            cache: Arc::clone(&self.cache),
            tx,
            repaint: ctx.clone(),
        });
        self.workers.pending = Some(Pending {
            region: id,
            rect,
            retranslate: bypass_cache,
            rx,
        });
        if clear_error {
            self.error = None;
        }
    }

    fn drive_batch_queue(&mut self, ctx: &egui::Context) {
        if self.workers.pending.is_some() {
            return;
        }
        while let Some(next) = self.workers.queue.pop_front() {
            let still_valid = self.session.as_ref().is_some_and(|s| {
                s.document.regions.iter().any(|r| r.id == next)
                    && !s
                        .results
                        .get(&next)
                        .is_some_and(|t| t.is_current(&self.settings))
            });
            if still_valid {
                self.start_translation(next, false, false, ctx);
                if self.workers.pending.is_none() {
                    self.workers.queue.clear();
                    self.workers.batch_active = false;
                }
                break;
            }
        }
        if self.workers.pending.is_none() && self.workers.queue.is_empty() {
            self.workers.batch_active = false;
        }
    }

    fn sync_window_title(&mut self, ctx: &egui::Context) {
        let new_title = match self.session.as_ref() {
            Some(session) => {
                let path = session
                    .project_path
                    .as_ref()
                    .unwrap_or(&session.source_path);
                let name = path
                    .file_name()
                    .map(|s| s.to_string_lossy())
                    .unwrap_or_default();
                let dirty = if session.dirty { " *" } else { "" };
                format!("expat-junk — {name}{dirty}")
            }
            None => "expat-junk".to_string(),
        };
        if self.title != new_title {
            self.title = new_title.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(new_title));
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_workers(&ctx);

        if self.workers.loading.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Opening document…");
            });
            ui.disable();
        }
        if self.confirmation.is_some() {
            ui.disable();
        }

        let close_requested = ctx.input(|i| i.viewport().close_requested());
        let has_unsaved = self.has_unsaved_work();
        if close_requested && has_unsaved {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        let mut action: Option<Action> =
            if close_requested && has_unsaved && self.confirmation.is_none() {
                Some(Action::Quit)
            } else {
                None
            };

        action = action.or_else(|| self.show_topbar(ui));
        action = action.or_else(|| self.show_info_panel(ui));
        self.show_central_panel(ui, &ctx);
        self.show_settings_window(&ctx);

        // Keyboard shortcuts (only when no text widget owns keyboard focus).
        let has_session = self.session.is_some();
        let can_export = has_session && self.workers.exporting.is_none();
        if action.is_none()
            && self.workers.loading.is_none()
            && self.confirmation.is_none()
            && !ctx.egui_wants_keyboard_input()
        {
            action = ctx.input_mut(|i| {
                if has_session && i.consume_key(egui::Modifiers::COMMAND, egui::Key::S) {
                    Some(Action::SaveProject)
                } else if i.consume_key(egui::Modifiers::COMMAND, egui::Key::O) {
                    Some(Action::Open(OpenTarget::DocumentDialog))
                } else if can_export && i.consume_key(egui::Modifiers::COMMAND, egui::Key::E) {
                    Some(Action::Export)
                } else {
                    None
                }
            });
        }

        // OS open requests wait until loading finishes and share the discard guard.
        if action.is_none() && self.workers.loading.is_none() && self.confirmation.is_none() {
            match self.open_requests.take() {
                Ok(Some(path)) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    action = Some(Action::Open(OpenTarget::Path(path)));
                }
                Err(message) => self.error = Some(message.into()),
                Ok(None) => {}
            }
        }

        action = protect_session(action, self.has_unsaved_work(), &mut self.confirmation);
        if self.confirmation.is_some() {
            let response = egui::Modal::new(egui::Id::new("unsaved_project")).show(&ctx, |ui| {
                ui.set_max_width(360.0);
                ui.heading("Unsaved project");
                ui.label(
                    "Discard unsaved changes and pending work? \
                     Cancel and save the project first to keep your work.",
                );
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        Some(false)
                    } else if ui.button("Discard and continue").clicked() {
                        Some(true)
                    } else {
                        None
                    }
                })
                .inner
            });
            if response.inner == Some(true) {
                action = self.confirmation.take();
            } else if response.inner == Some(false) || response.should_close() {
                self.confirmation = None;
            }
        }

        if let Some(action) = action {
            self.execute_action(action, &ctx);
        }

        self.drive_batch_queue(&ctx);
        self.sync_window_title(&ctx);
    }
}

fn direction_label(direction: Direction) -> &'static str {
    match direction {
        Direction::Auto => "Automatic",
        Direction::LeftToRight => "Left to right",
        Direction::RightToLeft => "Right to left",
        Direction::VerticalRightToLeft => "Vertical Japanese",
    }
}

fn show_translated_region(
    ui: &mut egui::Ui,
    session: &mut Session,
    settings: &Settings,
    id: RegionId,
    can_translate: bool,
) -> Option<Action> {
    let mut action = None;
    let region_height = session
        .document
        .regions
        .iter()
        .find(|r| r.id == id)
        .map(|r| r.rect.h.min(48.0))
        .unwrap_or(16.0);
    let t = session.results.get_mut(&id).expect("checked by caller");

    badge(ui, t.method);
    if !t.is_current(settings) {
        ui.colored_label(
            egui::Color32::YELLOW,
            "Translation uses previous language, provider, or context. Re-translate to update it.",
        );
    }
    if let Some(previous) = &t.settings {
        ui.small(format!(
            "{} → {}",
            previous.backend.provider_label(),
            previous.target_lang
        ));
    }
    ui.separator();

    reference_field(ui, "Source", &t.result.source_text);
    reference_field(ui, "Machine translation", &t.result.translation);
    if ui
        .add_enabled(can_translate, egui::Button::new("Re-translate"))
        .on_hover_text("Translate this region again (keeps layout/style, replaces text)")
        .clicked()
    {
        action = Some(Action::Translate);
    }
    ui.separator();

    ui.label("Text (rendered on the page)");
    let machine = t.result.translation.clone();
    let mut text = t.style.text.clone().unwrap_or_else(|| machine.clone());
    let resp = ui.add(
        egui::TextEdit::multiline(&mut text)
            .desired_rows(3)
            .desired_width(f32::INFINITY),
    );
    if resp.changed() {
        t.style.text = (text != machine).then_some(text);
        session.dirty = true;
    }
    if t.style.text.is_some() && ui.small_button("Reset to machine translation").clicked() {
        t.style.text = None;
        session.dirty = true;
    }
    ui.separator();

    ui.horizontal(|ui| {
        ui.label("Rotate");
        for (r, label, hover) in [
            (Rotate::None, "None", "Horizontal"),
            (
                Rotate::Cw,
                "↻ CW",
                "Clockwise — reads top-to-bottom (margin/label)",
            ),
            (
                Rotate::Ccw,
                "↺ CCW",
                "Counter-clockwise — reads bottom-to-top (chart axis)",
            ),
        ] {
            if ui
                .selectable_label(t.style.rotate == r, label)
                .on_hover_text(hover)
                .clicked()
            {
                t.style.rotate = r;
                session.dirty = true;
            }
        }
    });

    ui.horizontal(|ui| {
        ui.label("Align");
        for (j, label) in [
            (Justify::Left, "Left"),
            (Justify::Center, "Center"),
            (Justify::Right, "Right"),
        ] {
            if ui.selectable_label(t.style.justify == j, label).clicked() {
                t.style.justify = j;
                session.dirty = true;
            }
        }
    });

    ui.horizontal(|ui| {
        if ui.checkbox(&mut t.style.bold, "Bold").changed() {
            session.dirty = true;
        }
        ui.separator();
        let mut on = t.style.size_pt.is_some();
        if ui.checkbox(&mut on, "Font size").changed() {
            t.style.size_pt = on.then_some(region_height);
            session.dirty = true;
        }
        if let Some(size) = t.style.size_pt.as_mut() {
            if ui
                .add(
                    egui::DragValue::new(size)
                        .speed(0.5)
                        .range(4.0..=400.0)
                        .suffix(" pt"),
                )
                .changed()
            {
                session.dirty = true;
            }
        } else {
            ui.weak("(auto-fit)");
        }
    });

    ui.horizontal(|ui| {
        let mut on = t.style.background.is_some();
        if ui.checkbox(&mut on, "Override background").changed() {
            t.style.background = on.then_some([255, 255, 255]);
            session.dirty = true;
        }
        if let Some(color) = t.style.background.as_mut() {
            if ui.color_edit_button_srgb(color).changed() {
                session.dirty = true;
            }
        } else {
            ui.weak("(auto-matched to page)");
        }
    });

    if !t.result.alternatives.is_empty() {
        ui.separator();
        ui.label("Alternatives");
        for alt in &t.result.alternatives {
            ui.monospace(alt);
        }
    }
    if let Some(expl) = &t.result.explanation {
        ui.separator();
        ui.label("Notes");
        ui.label(expl);
    }

    action
}

/// A language dropdown bound to a persisted code. Returns true on change.
fn language_combo(
    ui: &mut egui::Ui,
    label: &str,
    salt: &str,
    current: &mut String,
    selected_name: &str,
    code_of: impl Fn(&Language) -> &'static str,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(label);
        egui::ComboBox::from_id_salt(salt)
            .selected_text(selected_name)
            .show_ui(ui, |ui| {
                for lang in crate::config::LANGUAGES {
                    let code = code_of(lang);
                    if ui
                        .selectable_label(current.as_str() == code, lang.name)
                        .clicked()
                    {
                        *current = code.to_owned();
                        changed = true;
                    }
                }
            });
    });
    changed
}

/// A labelled, read-only-but-copyable text field.
fn reference_field(ui: &mut egui::Ui, label: &str, text: &str) {
    ui.horizontal(|ui| {
        ui.label(label);
        if ui.small_button("Copy").clicked() {
            ui.ctx().copy_text(text.to_owned());
        }
    });
    ui.add(egui::Label::new(egui::RichText::new(text).monospace()).selectable(true));
}

/// A small colored badge naming how the source text was/will be obtained.
fn badge(ui: &mut egui::Ui, method: SourceMethod) {
    ui.label(
        egui::RichText::new(format!("source: {}", method.label()))
            .small()
            .color(method.color()),
    );
}

/// Worker body (runs off the UI thread): resolve source text, hit the cache, or
/// translate and cache the result.
fn run_translation(
    translator: Result<Box<dyn Translator + Send>>,
    crop: image::RgbaImage,
    text_layer: Option<String>,
    settings: Settings,
    bypass_cache: bool,
    cache: Arc<Mutex<TranslationCache>>,
) -> Result<Translated> {
    let (provider, model) = backend_ids(&settings.backend);
    let is_vision = matches!(settings.backend, Backend::GeminiVision { .. });
    let (target_lang, source_lang, context) = (
        &settings.target_lang,
        &settings.source_lang,
        &settings.context,
    );

    // Only run local Tesseract OCR for text-only backends when no PDF text layer
    // exists; vision models read the image directly without OCR noise.
    let (source_text, method) = match text_layer {
        Some(t) => (Some(t), SourceMethod::TextLayer),
        None if is_vision => (None, SourceMethod::ImageOnly),
        None => match ocr::recognize(&crop, source_lang) {
            Ok(t) if !t.trim().is_empty() => (Some(t), SourceMethod::Ocr),
            Ok(_) => (None, SourceMethod::ImageOnly),
            Err(e) => {
                return Err(e.context(
                    "Reading source text: use Gemini for vision, or enable/configure local OCR",
                ));
            }
        },
    };

    let source_iso = (method == SourceMethod::Ocr)
        .then(|| Language::iso_for_ocr(source_lang))
        .flatten();
    let key = cache::key_request(
        provider,
        &model,
        target_lang,
        source_iso,
        if provider == "google" { "" } else { context },
        source_text.as_deref(),
        is_vision.then_some(&crop),
    );
    if !bypass_cache
        && let Some(result) = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("translation cache lock poisoned"))?
            .get(&key)
    {
        return Ok(Translated {
            result,
            method,
            style: RegionStyle::default(),
            settings: Some(settings),
        });
    }

    let req = TranslationRequest {
        image: &crop,
        source_text: source_text.as_deref(),
        source_lang: source_iso,
        target_lang,
        context,
    };
    let result = translator?.translate(&req)?;
    cache
        .lock()
        .map_err(|_| anyhow::anyhow!("translation cache lock poisoned"))?
        .insert(key, result.clone());
    Ok(Translated {
        result,
        method,
        style: RegionStyle::default(),
        settings: Some(settings),
    })
}

/// Provider id and model string used for cache keys.
fn backend_ids(backend: &Backend) -> (&'static str, String) {
    match backend {
        Backend::GeminiVision { model } => ("gemini", model.clone()),
        Backend::TesseractText { api } => (backend.secret_id(), format!("{api:?}")),
    }
}

/// Build the configured translator, pulling the API key from secrets/env.
fn build_translator(settings: &Settings, secrets: &Secrets) -> Result<Box<dyn Translator + Send>> {
    let api_key = crate::config::load_api_key(secrets, &settings.backend)?;
    Ok(match &settings.backend {
        Backend::GeminiVision { model } => Box::new(GeminiVision {
            api_key,
            model: model.clone(),
        }),
        Backend::TesseractText { api } => Box::new(TesseractText { api: *api, api_key }),
    })
}

fn rect_signature(rect: crate::document::Rect) -> [f32; 4] {
    [rect.x, rect.y, rect.w, rect.h]
}

fn pending_is_current(
    p: &Pending,
    translated: &Translated,
    doc: Option<&Document>,
    settings: &Settings,
) -> bool {
    translated.is_current(settings)
        && doc.is_some_and(|doc| {
            doc.regions
                .iter()
                .any(|r| r.id == p.region && rect_signature(r.rect) == p.rect)
        })
}

fn start_loading(path: PathBuf, ctx: &egui::Context) -> Loading {
    let (tx, rx) = mpsc::channel();
    let source = path.clone();
    let repaint = ctx.clone();
    std::thread::spawn(move || {
        let is_project = source
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(project::EXTENSION));
        let result = if is_project {
            project::Project::load(&source).and_then(|p| {
                project::open_document(&p)
                    .map(|(doc, warning)| Loaded::Project(Box::new(p), doc, warning))
            })
        } else {
            Document::open(&source).map(Loaded::Document)
        };
        let _ = tx.send(result);
        repaint.request_repaint();
    });
    Loading { path, rx }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Rect;
    use crate::translate::TranslationResult;

    fn test_app(dir: &std::path::Path) -> App {
        let settings_path = dir.join("settings.json");
        let (secrets, _) = Secrets::load_from(dir.join("secrets.json"));
        App {
            open_requests: OpenRequests::default(),
            confirmation: None,
            global_settings: Settings::default(),
            settings_path_override: Some(settings_path),
            settings: Settings::default(),
            session: None,
            cache: Arc::new(Mutex::new(TranslationCache::with_path(Some(
                dir.join("cache.json"),
            )))),
            workers: Workers::default(),
            settings_warning: None,
            secrets_warning: None,
            error: None,
            doc_view: DocView::default(),
            view_state: ViewState::default(),
            overlay: TranslationOverlay::default(),
            show_translations: true,
            secrets,
            show_settings: false,
            api_key_input: String::new(),
            title: String::new(),
        }
    }

    #[test]
    fn desktop_paths_load_images_projects_and_errors_on_workers() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("書類 with spaces.png");
        image::RgbaImage::new(10, 20).save(&image).unwrap();
        let ctx = egui::Context::default();
        let load = |path| {
            start_loading(path, &ctx)
                .rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
        };
        let Loaded::Document(doc) = load(image.clone()).unwrap() else {
            panic!("image loaded as a project");
        };
        assert_eq!(doc.pages.len(), 1);

        let settings = Settings {
            context: "saved context".into(),
            ..Settings::default()
        };
        let project = project::build(image, 0, &settings, &doc, HashMap::new());
        let path = dir.path().join("session.EXPJ");
        project.save(&path).unwrap();
        let Loaded::Project(project, reopened, warning) = load(path).unwrap() else {
            panic!("project loaded as an image");
        };
        assert!(warning.is_none());
        assert_eq!(project.context, "saved context");
        assert_eq!(reopened.pages.len(), 1);
        assert!(load(dir.path().join("missing.pdf")).is_err());
    }

    #[test]
    fn project_open_preserves_global_settings_and_startup_warning_survives_load() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(dir.path());
        app.settings_warning = Some("Parsing settings.json: invalid syntax".into());
        app.secrets_warning = Some("Parsing secrets.json: invalid syntax".into());
        app.confirmation = Some(Action::Quit);

        let image = dir.path().join("page.png");
        image::RgbaImage::new(20, 20).save(&image).unwrap();
        let doc = Document::open(&image).unwrap();
        let proj_settings = Settings {
            backend: Backend::TesseractText {
                api: TextApi::DeepL,
            },
            target_lang: "fr".into(),
            context: "French form".into(),
            ..Settings::default()
        };
        let proj = project::build(image.clone(), 0, &proj_settings, &doc, HashMap::new());
        let proj_path = dir.path().join("work.expj");
        proj.save(&proj_path).unwrap();

        let (tx, rx) = mpsc::channel();
        tx.send(Ok(Loaded::Project(
            Box::new(project::Project::load(&proj_path).unwrap()),
            Document::open(&image).unwrap(),
            None,
        )))
        .unwrap();
        app.workers.loading = Some(Loading {
            path: proj_path,
            rx,
        });
        app.poll_workers(&ctx);

        // Global preferences stay at the user's defaults, while session settings use the project.
        assert_eq!(app.global_settings.target_lang, "en");
        assert_eq!(app.settings.target_lang, "fr");
        assert_eq!(app.settings.context, "French form");
        // Stale confirmation modal is cleared, while startup warnings are preserved.
        assert!(app.confirmation.is_none());
        assert!(app.settings_warning.is_some());
        assert!(app.secrets_warning.is_some());

        // Changing reading_direction inside the project saves only that field to global_settings,
        // clearing `settings_warning` without prematurely dismissing `secrets_warning`.
        app.settings.reading_direction = Direction::VerticalRightToLeft;
        app.global_settings.reading_direction = app.settings.reading_direction;
        app.persist_global_settings();
        assert!(app.settings_warning.is_none());
        assert!(app.secrets_warning.is_some());
        let (reloaded, _) = Settings::load_from(app.settings_path_override.as_ref().unwrap());
        assert_eq!(reloaded.target_lang, "en");
        assert_eq!(reloaded.backend, Backend::default());
        assert_eq!(reloaded.reading_direction, Direction::VerticalRightToLeft);
    }

    #[test]
    fn retranslate_replaces_edited_text_and_batch_skips_empty_regions() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(dir.path());
        let image = dir.path().join("page.png");
        image::RgbaImage::new(100, 100).save(&image).unwrap();
        let mut doc = Document::open(&image).unwrap();
        let r1 = doc.add_region(
            0,
            Rect {
                x: 5.0,
                y: 5.0,
                w: 20.0,
                h: 20.0,
            },
        );
        let r2 = doc.add_region(
            0,
            Rect {
                x: 30.0,
                y: 5.0,
                w: 20.0,
                h: 20.0,
            },
        );
        let mut session = Session::new(doc, image);
        session.results.insert(
            r1,
            Translated {
                result: result("old machine"),
                method: SourceMethod::ImageOnly,
                style: RegionStyle {
                    text: Some("old manual edit".into()),
                    bold: true,
                    rotate: Rotate::Cw,
                    ..RegionStyle::default()
                },
                settings: Some(app.settings.clone()),
            },
        );
        app.session = Some(session);

        // Explicit Re-translate clears stale `style.text` while keeping `bold` and `rotate`.
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(Translated {
            result: result("new machine"),
            method: SourceMethod::ImageOnly,
            style: RegionStyle::default(),
            settings: Some(app.settings.clone()),
        }))
        .unwrap();
        app.workers.pending = Some(Pending {
            region: r1,
            rect: [5.0, 5.0, 20.0, 20.0],
            retranslate: true,
            rx,
        });
        app.poll_workers(&ctx);
        let updated = &app.session.as_ref().unwrap().results[&r1];
        assert_eq!(updated.display_text(), "new machine");
        assert!(updated.style.bold);
        assert_eq!(updated.style.rotate, Rotate::Cw);

        // In a batch, `NoTextInRegion` errors skip blank boxes without clearing the remaining
        // queue, and accumulate an accurate count through the final queued region.
        app.workers.batch_active = true;
        app.workers.batch_skipped = 0;
        app.workers.queue.push_back(r2);
        let (tx, rx) = mpsc::channel();
        tx.send(Err(NoTextInRegion("blank box 1").into())).unwrap();
        app.workers.pending = Some(Pending {
            region: r1,
            rect: [5.0, 5.0, 20.0, 20.0],
            retranslate: false,
            rx,
        });
        app.poll_workers(&ctx);
        assert_eq!(app.workers.queue.len(), 1);
        assert!(app.workers.batch_active);
        assert_eq!(app.workers.batch_skipped, 1);
        app.drive_batch_queue(&ctx);
        assert!(app.workers.pending.is_some());
        assert_eq!(
            app.error.as_deref(),
            Some("Skipped 1 empty region with no detectable text.")
        );

        // When the final region in the batch is also empty, it increments to 2 and ends the batch.
        let (tx, rx) = mpsc::channel();
        tx.send(Err(NoTextInRegion("blank box 2").into())).unwrap();
        app.workers.pending = Some(Pending {
            region: r2,
            rect: [30.0, 5.0, 20.0, 20.0],
            retranslate: false,
            rx,
        });
        app.poll_workers(&ctx);
        assert!(!app.workers.batch_active);
        assert_eq!(
            app.error.as_deref(),
            Some("Skipped 2 empty regions with no detectable text.")
        );

        // Cancelling active work detaches the worker so new work isn't blocked behind it.
        let (_tx, rx) = mpsc::channel();
        app.workers.pending = Some(Pending {
            region: r1,
            rect: [5.0, 5.0, 20.0, 20.0],
            retranslate: false,
            rx,
        });
        app.workers.clear_translation_work();
        assert!(app.workers.translation_tx.is_none());

        app.workers.queue.push_back(r1);
        let (tx, rx) = mpsc::channel();
        tx.send(Err(anyhow::anyhow!("HTTP 401 unauthorized")))
            .unwrap();
        app.workers.pending = Some(Pending {
            region: r2,
            rect: [30.0, 5.0, 20.0, 20.0],
            retranslate: false,
            rx,
        });
        app.poll_workers(&ctx);
        assert!(app.workers.queue.is_empty());

        // Persistent worker thread processes multiple jobs sequentially on one channel.
        for region in [r1, r2] {
            let input = app
                .session
                .as_ref()
                .unwrap()
                .document
                .region_input(region)
                .unwrap();
            let (tx, rx) = mpsc::channel();
            app.workers.send_translation(TranslationJob {
                input,
                translator: Ok(Box::new(Stub)),
                settings: app.settings.clone(),
                bypass_cache: true,
                cache: Arc::clone(&app.cache),
                tx,
                repaint: ctx.clone(),
            });
            let out = rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert_eq!(out.result.translation, "fresh");
        }
    }

    struct Stub;
    impl Translator for Stub {
        fn translate(&self, _: &TranslationRequest) -> Result<TranslationResult> {
            Ok(result("fresh"))
        }
    }

    fn result(text: &str) -> TranslationResult {
        TranslationResult {
            source_text: "source".into(),
            translation: text.into(),
            alternatives: vec![],
            explanation: None,
        }
    }

    #[test]
    fn retranslate_bypasses_cached_result() {
        let dir = tempfile::tempdir().unwrap();
        let crop = image::RgbaImage::new(8, 8);
        let cache = Arc::new(Mutex::new(TranslationCache::with_path(Some(
            dir.path().join("cache.json"),
        ))));
        let key = cache::key_request("google", "Google", "en", None, "", Some("source"), None);
        cache.lock().unwrap().insert(key, result("cached"));
        let run = |bypass| {
            run_translation(
                Ok(Box::new(Stub)),
                crop.clone(),
                Some("source".into()),
                Settings {
                    backend: Backend::TesseractText {
                        api: TextApi::Google,
                    },
                    ..Settings::default()
                },
                bypass,
                Arc::clone(&cache),
            )
            .unwrap()
        };
        let cached_without_key = run_translation(
            Err(anyhow::anyhow!("missing API key")),
            crop.clone(),
            Some("source".into()),
            Settings {
                backend: Backend::TesseractText {
                    api: TextApi::Google,
                },
                ..Settings::default()
            },
            false,
            Arc::clone(&cache),
        )
        .unwrap();
        assert_eq!(cached_without_key.result.translation, "cached");
        assert_eq!(run(false).result.translation, "cached");
        assert_eq!(run(true).result.translation, "fresh");
        assert_eq!(run(false).result.translation, "fresh");
    }

    #[test]
    fn vision_backend_uses_image_only_without_running_ocr() {
        let dir = tempfile::tempdir().unwrap();
        let crop = image::RgbaImage::new(8, 8);
        let cache = Arc::new(Mutex::new(TranslationCache::with_path(Some(
            dir.path().join("cache.json"),
        ))));
        let translated = run_translation(
            Ok(Box::new(Stub)),
            crop,
            None,
            Settings::default(),
            false,
            cache,
        )
        .unwrap();
        assert!(translated.method == SourceMethod::ImageOnly);
        assert_eq!(translated.result.translation, "fresh");
    }

    #[test]
    fn pending_result_ignores_unrelated_settings_and_rejects_moved_or_retargeted_regions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.png");
        image::RgbaImage::new(100, 100).save(&path).unwrap();
        let mut doc = Document::open(&path).unwrap();
        let rect = Rect {
            x: 1.0,
            y: 2.0,
            w: 20.0,
            h: 20.0,
        };
        let id = doc.add_region(0, rect);
        let settings = Settings::default();
        let (_, rx) = mpsc::channel();
        let pending = Pending {
            region: id,
            rect: rect_signature(rect),
            retranslate: false,
            rx,
        };
        let vision_result = Translated {
            result: result("hello"),
            method: SourceMethod::ImageOnly,
            style: RegionStyle::default(),
            settings: Some(settings.clone()),
        };
        assert!(pending_is_current(
            &pending,
            &vision_result,
            Some(&doc),
            &settings
        ));

        // Changing OCR `source_lang` while a Gemini Vision request is in flight
        // must not discard it.
        let mut unrelated = settings.clone();
        unrelated.source_lang = "jpn".into();
        assert!(pending_is_current(
            &pending,
            &vision_result,
            Some(&doc),
            &unrelated
        ));

        let mut retargeted = settings.clone();
        retargeted.target_lang = "ja".into();
        assert!(!pending_is_current(
            &pending,
            &vision_result,
            Some(&doc),
            &retargeted
        ));

        doc.region_mut(id).unwrap().rect.x += 1.0;
        assert!(!pending_is_current(
            &pending,
            &vision_result,
            Some(&doc),
            &settings
        ));
        doc.remove_region(id);
        assert!(!pending_is_current(
            &pending,
            &vision_result,
            Some(&doc),
            &settings
        ));
        assert!(!pending_is_current(
            &pending,
            &vision_result,
            None,
            &settings
        ));
    }

    #[test]
    fn loaded_document_surfaces_open_warning() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(dir.path());
        let tiff_path = dir.path().join("multi.tiff");
        // Write a valid 1-page TIFF and append a second IFD pointer so `Document::open`
        // decodes page 1 and records a multi-page TIFF open warning.
        let mut tiff_bytes = Vec::new();
        {
            let mut cursor = std::io::Cursor::new(&mut tiff_bytes);
            image::RgbaImage::from_pixel(4, 4, image::Rgba([255; 4]))
                .write_to(&mut cursor, image::ImageFormat::Tiff)
                .unwrap();
        }
        // Patch the 4-byte next-IFD offset at the end of IFD0 to a non-zero offset.
        let le = &tiff_bytes[0..2] == b"II";
        let ifd0 = if le {
            u32::from_le_bytes(tiff_bytes[4..8].try_into().unwrap()) as usize
        } else {
            u32::from_be_bytes(tiff_bytes[4..8].try_into().unwrap()) as usize
        };
        let count = if le {
            u16::from_le_bytes(tiff_bytes[ifd0..ifd0 + 2].try_into().unwrap()) as usize
        } else {
            u16::from_be_bytes(tiff_bytes[ifd0..ifd0 + 2].try_into().unwrap()) as usize
        };
        let next_pos = ifd0 + 2 + count * 12;
        let fake_next = (tiff_bytes.len() as u32).to_le_bytes();
        let fake_next_be = (tiff_bytes.len() as u32).to_be_bytes();
        tiff_bytes[next_pos..next_pos + 4].copy_from_slice(if le {
            &fake_next
        } else {
            &fake_next_be
        });
        std::fs::write(&tiff_path, &tiff_bytes).unwrap();

        let doc = Document::open(&tiff_path).unwrap();
        assert!(doc.open_warning().is_some());
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(Loaded::Document(doc))).unwrap();
        app.workers.loading = Some(Loading {
            path: tiff_path,
            rx,
        });
        app.poll_workers(&ctx);
        assert!(
            app.error
                .as_deref()
                .is_some_and(|e| e.contains("TIFF has multiple pages"))
        );
    }
}
