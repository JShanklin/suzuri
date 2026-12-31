//! Error squiggles, completions, navigation and refactoring in Rust cells, from the same
//! rust-analyzer that serves `.rs` files.
//!
//! rust-analyzer works on Cargo packages, so the notebook is kept as one, in a hidden
//! folder of the project: its cells make up `src/main.rs` (see `source`) and its `:dep`
//! commands the manifest. Everything asked about a cell is asked about that file, and the
//! answers are moved back. The kernel answers what rust-analyzer does not know.

use super::kernel_intelligence::KernelIntelligence;
use super::*;
use crate::notebook::notebook_ui::autosave::replace_contents;
use clock::Global as Version;
use collections::{BTreeMap, HashSet};
use editor::{
    CodeActionProvider, CompletionContext, CompletionProvider, Editor, GotoDefinitionKind, Inlay,
    RenameTarget, SemanticsProvider,
};
use gpui::{AnyWindowHandle, AsyncApp, Global, Subscription, WeakEntity};
use language::{
    Anchor, Buffer, BufferEvent, BufferId, BufferRow, BufferSnapshot, Diagnostic, DiagnosticEntry,
    DiagnosticSet, DiagnosticSeverity, LanguageServerId, Location, Point, ToOffset as _,
    language_settings::LanguageSettings,
};
use lsp::LanguageServerName;
use postage::stream::Stream as _;
use project::{
    CodeAction, Completion, CompletionResponse, CompletionSource, DocumentHighlight, Hover,
    InlayHint, InlayId, InvalidationStrategy, LocationLink, PrepareRenameResponse,
    ProjectTransaction,
    lsp_command::SignatureHelp,
    lsp_store::{BufferSemanticTokens, CacheInlayHints, LspStoreEvent, OpenLspBufferHandle},
    project_settings::ProjectSettings,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use sha2::{Digest as _, Sha256};
use source::{NotebookSource, Syntax};
use std::{
    cell::RefCell,
    ops::Range,
    path::{Path, PathBuf},
    time::Duration,
};
use util::rel_path::RelPath;
use workspace::Workspace;

pub(super) mod source;

/// How long typing has to pause before the file is saved, which is when rust-analyzer has
/// Cargo check it.
const CHECK_DELAY: Duration = Duration::from_millis(500);

/// Cargo has nothing to say about an empty package, but reports an empty workspace.
const ROOT_MANIFEST: &str =
    "[package]\nname = \"notebooks\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n";

/// The source of the problems found here, before the file reaches rust-analyzer.
const BALANCE_CHECK: LanguageServerId = LanguageServerId(usize::MAX);

/// The packages in use. The same notebook can be open twice, with different edits.
#[derive(Default)]
struct PackagesInUse(HashSet<PathBuf>);

impl Global for PackagesInUse {}

pub(super) struct RustAnalysis {
    notebook: WeakEntity<NotebookEditor>,
    notebook_item: Entity<NotebookItem>,
    project: Entity<Project>,
    cells: Vec<AnalyzedCell>,
    package: Option<Package>,
    starting: Option<Task<()>>,
    waiting_for_trust: Option<Subscription>,
    source: NotebookSource,
    /// Counts the operations that are changing the package's file and expect to find
    /// nothing but their own changes in it.
    file_in_use: usize,
    check: Option<Task<()>>,
    diagnostics_request: Option<Task<()>>,
    manifest_update: Option<Task<()>>,
    inlay_hints_update: Option<Task<()>>,
    /// The servers whose diagnostics were last put in the cells.
    published: HashSet<LanguageServerId>,
}

struct AnalyzedCell {
    id: CellId,
    buffer: Entity<Buffer>,
    editor: WeakEntity<Editor>,
    snapshot: BufferSnapshot,
    syntax: Syntax,
    /// The `:dep` commands the user has agreed to. Fetching a crate runs its build script,
    /// so a half-typed name must not be taken for one: they count from when the notebook
    /// is opened in a trusted folder, or from when the cell is run.
    dependencies: Vec<String>,
    inlay_hints: Vec<InlayId>,
    _subscription: Subscription,
}

impl AnalyzedCell {
    fn is_rust(&self) -> bool {
        self.snapshot
            .language()
            .is_some_and(|language| language.name() == "Rust")
    }

    fn refresh(&mut self, cx: &App) {
        self.snapshot = self.buffer.read(cx).snapshot();
        self.syntax = Syntax::of(&self.snapshot);
    }
}

struct Package {
    folder: PathBuf,
    manifest: String,
    file: Entity<Buffer>,
    _registration: OpenLspBufferHandle,
    _subscriptions: [Subscription; 2],
}

impl RustAnalysis {
    pub(super) fn new(
        notebook: WeakEntity<NotebookEditor>,
        notebook_item: Entity<NotebookItem>,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.on_release(|this, cx| this.stop(cx)).detach();
        Self {
            notebook,
            notebook_item,
            project,
            cells: Vec::new(),
            package: None,
            starting: None,
            waiting_for_trust: None,
            source: NotebookSource::default(),
            file_in_use: 0,
            check: None,
            diagnostics_request: None,
            manifest_update: None,
            inlay_hints_update: None,
            published: HashSet::default(),
        }
    }

    /// Takes the notebook's code cells in order. Called whenever the notebook notifies.
    pub(super) fn set_cells(
        &mut self,
        cells: Vec<(CellId, Entity<Editor>, Entity<Buffer>)>,
        cx: &mut Context<Self>,
    ) {
        if cells.len() == self.cells.len()
            && cells
                .iter()
                .zip(&self.cells)
                .all(|((_, _, buffer), cell)| *buffer == cell.buffer)
        {
            return;
        }
        let mut previous = std::mem::take(&mut self.cells)
            .into_iter()
            .map(|cell| (cell.buffer.entity_id(), cell))
            .collect::<HashMap<_, _>>();
        self.cells = cells
            .into_iter()
            .map(|(id, editor, buffer)| {
                previous.remove(&buffer.entity_id()).unwrap_or_else(|| {
                    let snapshot = buffer.read(cx).snapshot();
                    AnalyzedCell {
                        id,
                        editor: editor.downgrade(),
                        syntax: Syntax::of(&snapshot),
                        snapshot,
                        dependencies: Vec::new(),
                        inlay_hints: Vec::new(),
                        _subscription: cx.subscribe(&buffer, Self::on_cell_event),
                        buffer,
                    }
                })
            })
            .collect();
        self.cells_changed(cx);
        self.update_manifest(cx);
    }

    fn on_cell_event(
        &mut self,
        buffer: Entity<Buffer>,
        event: &BufferEvent,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            event,
            BufferEvent::Edited { .. } | BufferEvent::Reparsed | BufferEvent::LanguageChanged(_)
        ) {
            if let Some(cell) = self.cells.iter_mut().find(|cell| cell.buffer == buffer) {
                cell.refresh(cx);
            }
            self.cells_changed(cx);
        }
    }

    fn cells_changed(&mut self, cx: &mut Context<Self>) {
        if !self.cells.iter().any(AnalyzedCell::is_rust) {
            self.stop(cx);
        } else if self.package.is_some() {
            self.write_file(cx);
        } else {
            self.start(cx);
        }
    }

    /// The user ran a cell, and with it its `:dep` commands.
    pub(super) fn cell_was_run(&mut self, id: &CellId, cx: &mut Context<Self>) {
        if let Some(cell) = self.cells.iter_mut().find(|cell| cell.id == *id) {
            cell.dependencies = source::dependency_commands(&cell.snapshot.text());
            self.update_manifest(cx);
        }
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        // A remote project's language servers cannot see a folder on this computer.
        if self.starting.is_some()
            || self.waiting_for_trust.is_some()
            || !self.project.read(cx).is_local()
        {
            return;
        }
        // The package's own folder is hidden, and such folders are always trusted.
        if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
            let worktree_store = self.project.read(cx).worktree_store();
            let worktree_id = self.notebook_item.read(cx).project_path.worktree_id;
            let is_trusted = trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                trusted_worktrees.require_trust(&worktree_store, worktree_id, cx)
            });
            if !is_trusted {
                self.waiting_for_trust =
                    Some(cx.subscribe(&trusted_worktrees, |this, _, event, cx| {
                        if matches!(event, TrustedWorktreesEvent::Trusted(..)) {
                            this.waiting_for_trust = None;
                            this.cells_changed(cx);
                        }
                    }));
                return;
            }
        }
        for cell in &mut self.cells {
            cell.dependencies = source::dependency_commands(&cell.snapshot.text());
        }
        self.starting = Some(cx.spawn(async move |this, cx| {
            let package = Self::create_package(&this, cx).await.log_err();
            this.update(cx, |this, cx| {
                if let Some(package) = package {
                    this.package = Some(package);
                    this.starting = None;
                    this.add_folder_to_servers(cx);
                    this.write_file(cx);
                    this.update_manifest(cx);
                }
            })
            .ok();
        }));
    }

    fn stop(&mut self, cx: &mut App) {
        self.starting = None;
        self.check = None;
        self.diagnostics_request = None;
        self.manifest_update = None;
        self.inlay_hints_update = None;
        let Some(package) = self.package.take() else {
            return;
        };
        if let Ok(uri) = lsp::Uri::from_file_path(&package.folder) {
            for server in self.servers(&package.file, cx) {
                server.remove_workspace_folder(uri.clone());
            }
        }
        cx.default_global::<PackagesInUse>()
            .0
            .remove(&package.folder);
        for server_id in std::mem::take(&mut self.published) {
            self.publish(server_id, HashMap::default(), cx);
        }
    }

    async fn create_package(this: &WeakEntity<Self>, cx: &mut AsyncApp) -> Result<Package> {
        let (project, fs, folder, text, manifest) = this.update(cx, |this, cx| {
            let fs = this.project.read(cx).fs().clone();
            let folder = this.reserve_folder(cx);
            this.source = this.assemble();
            (
                this.project.clone(),
                fs,
                folder,
                this.source.text.clone(),
                this.manifest(cx),
            )
        })?;
        let created = async {
            let manifest = manifest.await?;
            let packages = packages_folder();
            fs.create_dir(&packages.join(".cargo")).await?;
            // One notebook's crates are then already built for the next.
            fs.atomic_write(
                packages.join(".cargo").join("config.toml"),
                "[build]\ntarget-dir = \"../notebook_analysis_target\"\n".to_string(),
            )
            .await?;
            // Zed takes the outermost manifest for the root of a language server. With one
            // here, all notebooks share a rust-analyzer, and a rust-analyzer started for
            // the user's own code, which Zed registers at the worktree's root, is found.
            fs.atomic_write(packages.join("Cargo.toml"), ROOT_MANIFEST.to_string())
                .await?;
            fs.create_dir(&packages.join("src")).await?;
            fs.atomic_write(packages.join("src").join("lib.rs"), String::new())
                .await?;
            fs.create_dir(&folder.join("src")).await?;
            fs.atomic_write(folder.join("Cargo.toml"), manifest.clone())
                .await?;
            let file_path = folder.join("src").join("main.rs");
            fs.atomic_write(file_path.clone(), text).await?;

            let (worktree, _) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(&packages, false, cx)
                })
                .await?;
            // Zed looks for the manifest among the entries it knows, which may not have
            // the files that were just written.
            let (scan_complete, relative_folder) = worktree.read_with(cx, |worktree, _| {
                let worktree = worktree
                    .as_local()
                    .context("the package is on this computer")?;
                let name = folder
                    .strip_prefix(worktree.abs_path())
                    .context("the package is in the worktree")?
                    .to_string_lossy()
                    .into_owned();
                anyhow::Ok((
                    worktree.scan_complete(),
                    RelPath::from_unix_str(&name.replace('\\', "/"))?.into_arc(),
                ))
            })?;
            scan_complete.await;
            let relative = |path: &str| -> Result<Arc<RelPath>> {
                Ok(relative_folder
                    .join(RelPath::from_unix_str(path)?)
                    .as_rel_path()
                    .into_arc())
            };
            let relative_file = relative("src/main.rs")?;
            let mut entries_known = worktree.read_with(cx, |worktree, _| {
                Some(worktree.as_local()?.refresh_entries_for_paths(vec![
                    RelPath::from_unix_str("Cargo.toml").ok()?.into_arc(),
                    relative_folder.clone(),
                    relative("Cargo.toml").ok()?,
                    relative("src").ok()?,
                    relative_file.clone(),
                ]))
            });
            if let Some(entries_known) = &mut entries_known {
                entries_known.recv().await;
            }

            let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
            let file = project
                .update(cx, |project, cx| {
                    project.open_buffer((worktree_id, relative_file), cx)
                })
                .await?;
            anyhow::Ok((file, manifest))
        }
        .await;
        let (file, manifest) = match created {
            Ok(created) => created,
            Err(error) => {
                cx.update(|cx| {
                    cx.default_global::<PackagesInUse>().0.remove(&folder);
                });
                return Err(error.context("preparing a notebook for rust-analyzer"));
            }
        };
        this.update(cx, |this, cx| {
            let lsp_store = this.project.read(cx).lsp_store();
            Package {
                folder,
                manifest,
                _registration: this.project.update(cx, |project, cx| {
                    project.register_buffer_with_language_servers(&file, cx)
                }),
                _subscriptions: [
                    cx.subscribe(&file, |this, _, event, cx| {
                        if let BufferEvent::DiagnosticsUpdated = event {
                            this.publish_diagnostics(cx);
                        }
                    }),
                    cx.subscribe(&lsp_store, Self::on_lsp_store_event),
                ],
                file,
            }
        })
    }

    fn reserve_folder(&self, cx: &mut Context<Self>) -> PathBuf {
        let path = self.notebook_path(cx).unwrap_or_default();
        let digest = Sha256::digest(path.to_string_lossy().as_bytes());
        let name = digest
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let packages = packages_folder();
        let in_use = &mut cx.default_global::<PackagesInUse>().0;
        let mut folder = packages.join(&name);
        let mut copy = 1;
        while !in_use.insert(folder.clone()) {
            copy += 1;
            folder = packages.join(format!("{name}-{copy}"));
        }
        folder
    }

    fn notebook_path(&self, cx: &App) -> Option<PathBuf> {
        let path = &self.notebook_item.read(cx).project_path;
        self.project.read(cx).absolute_path(path, cx)
    }

    fn on_lsp_store_event(
        &mut self,
        _: Entity<project::LspStore>,
        event: &LspStoreEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            LspStoreEvent::LanguageServerAdded(..) => self.add_folder_to_servers(cx),
            LspStoreEvent::LanguageServerRemoved(server_id) => {
                if self.published.remove(server_id) {
                    self.publish(*server_id, HashMap::default(), cx);
                }
            }
            LspStoreEvent::RefreshInlayHints { server_id } => self.update_inlay_hints(
                InvalidationStrategy::RefreshRequested {
                    server_id: *server_id,
                },
                cx,
            ),
            _ => {}
        }
    }

    fn servers(&self, file: &Entity<Buffer>, cx: &mut App) -> Vec<Arc<lsp::LanguageServer>> {
        self.project
            .read(cx)
            .lsp_store()
            .update(cx, |lsp_store, cx| {
                file.update(cx, |file, cx| {
                    lsp_store
                        .running_language_servers_for_local_buffer(file, cx)
                        .map(|(_, server)| server.clone())
                        .collect()
                })
            })
    }

    /// The rust-analyzer that serves the notebook was started for another folder.
    fn add_folder_to_servers(&self, cx: &mut Context<Self>) {
        let Some(package) = &self.package else {
            return;
        };
        let Some(uri) = lsp::Uri::from_file_path(&package.folder).ok() else {
            return;
        };
        for server in self.servers(&package.file, cx) {
            if server.name() == LanguageServerName::new_static("rust-analyzer") {
                server.add_workspace_folder(uri.clone());
            }
        }
    }

    fn manifest(&self, cx: &App) -> Task<Result<String>> {
        let commands = self
            .cells
            .iter()
            .filter(|cell| cell.is_rust())
            .flat_map(|cell| cell.dependencies.clone())
            .collect::<Vec<_>>();
        let notebook_folder = self
            .notebook_path(cx)
            .and_then(|path| Some(path.parent()?.to_path_buf()))
            .unwrap_or_default();
        let fs = self.project.read(cx).fs().clone();
        cx.background_spawn(async move {
            let dependencies = source::dependencies(commands, &notebook_folder, fs.as_ref()).await;
            source::manifest("notebook-cells", dependencies)
        })
    }

    fn update_manifest(&mut self, cx: &mut Context<Self>) {
        if self.package.is_none() {
            return;
        }
        let manifest = self.manifest(cx);
        self.manifest_update = Some(cx.spawn(async move |this, cx| {
            Self::write_manifest(&this, manifest, cx).await.log_err();
        }));
    }

    async fn write_manifest(
        this: &WeakEntity<Self>,
        manifest: Task<Result<String>>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let manifest = manifest.await?;
        let Some((fs, path)) = this.read_with(cx, |this, cx| {
            let package = this.package.as_ref()?;
            (package.manifest != manifest).then(|| {
                (
                    this.project.read(cx).fs().clone(),
                    package.folder.join("Cargo.toml"),
                )
            })
        })?
        else {
            return Ok(());
        };
        fs.atomic_write(path.clone(), manifest.clone()).await?;
        this.update(cx, |this, cx| {
            let Some(package) = &mut this.package else {
                return;
            };
            package.manifest = manifest;
            let file = package.file.clone();
            // This is what makes rust-analyzer load the package again.
            this.notify_saved(&path, &this.servers(&file, cx));
        })
    }

    fn notify_saved(&self, path: &Path, servers: &[Arc<lsp::LanguageServer>]) {
        let Ok(uri) = lsp::Uri::from_file_path(path) else {
            return;
        };
        for server in servers {
            server
                .notify::<lsp::notification::DidSaveTextDocument>(lsp::DidSaveTextDocumentParams {
                    text_document: lsp::TextDocumentIdentifier::new(uri.clone()),
                    text: None,
                })
                .log_err();
        }
    }

    /// Zed tells only the servers started for a worktree that one of its files was saved.
    /// The one started for the user's own code has to be told here, or it would not have
    /// Cargo check the cells.
    fn notify_other_servers_of_save(&self, cx: &mut App) {
        let Some(package) = &self.package else {
            return;
        };
        let worktree_id = package
            .file
            .read(cx)
            .file()
            .map(|file| file.worktree_id(cx));
        let lsp_store = self.project.read(cx).lsp_store();
        let servers = self
            .servers(&package.file, cx)
            .into_iter()
            .filter(|server| {
                lsp_store
                    .read(cx)
                    .language_server_statuses()
                    .find(|(id, _)| *id == server.server_id())
                    .is_some_and(|(_, status)| status.worktree != worktree_id)
            })
            .collect::<Vec<_>>();
        self.notify_saved(&package.folder.join("src").join("main.rs"), &servers);
    }

    fn assemble(&self) -> NotebookSource {
        let texts = self
            .cells
            .iter()
            .enumerate()
            .filter(|(_, cell)| cell.is_rust())
            .map(|(index, cell)| (index, cell.snapshot.text(), &cell.syntax))
            .collect::<Vec<_>>();
        NotebookSource::new(
            texts
                .iter()
                .map(|(index, text, syntax)| (*index, text.as_str(), *syntax)),
        )
    }

    /// Makes the file match the cells.
    fn write_file(&mut self, cx: &mut Context<Self>) {
        if self.file_in_use > 0 {
            return;
        }
        let Some(package) = &self.package else {
            return;
        };
        let file = package.file.clone();
        self.source = self.assemble();
        file.update(cx, |file, cx| replace_contents(file, &self.source.text, cx));
        self.request_diagnostics(file, cx);
        self.check = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CHECK_DELAY).await;
            let save = this.update(cx, |this, cx| {
                this.publish_unbalanced(cx);
                this.update_inlay_hints(InvalidationStrategy::None, cx);
                let file = this.package.as_ref()?.file.clone();
                file.read(cx).is_dirty().then(|| {
                    this.project
                        .update(cx, |project, cx| project.save_buffer(file, cx))
                })
            });
            if let Ok(Some(save)) = save
                && save.await.log_err().is_some()
            {
                this.update(cx, |this, cx| this.notify_other_servers_of_save(cx))
                    .ok();
            }
        }));
    }

    /// rust-analyzer sends only Cargo's diagnostics unasked. It has to be asked for its own,
    /// which an editor does for the file it shows.
    fn request_diagnostics(&mut self, file: Entity<Buffer>, cx: &mut Context<Self>) {
        let settings = ProjectSettings::get_global(cx)
            .diagnostics
            .lsp_pull_diagnostics;
        if !settings.enabled {
            return;
        }
        let lsp_store = self.project.read(cx).lsp_store();
        self.diagnostics_request = Some(cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(settings.debounce_ms))
                .await;
            lsp_store
                .update(cx, |lsp_store, cx| {
                    lsp_store.pull_diagnostics_for_buffer(file, cx)
                })
                .await
                .log_err();
        }));
    }

    fn cell_index(&self, buffer: &Entity<Buffer>) -> Option<usize> {
        self.cells.iter().position(|cell| cell.buffer == *buffer)
    }

    /// Converts a range of the file to the cell it came from.
    fn range_in_cell(&self, range: &Range<Anchor>, cx: &App) -> Option<(usize, Range<Anchor>)> {
        let file = self.package.as_ref()?.file.read(cx);
        let (cell, range) = self
            .source
            .range_in_cell(range.start.to_offset(file)..range.end.to_offset(file))?;
        Some((cell, self.anchors(cell, range)?))
    }

    fn anchors(&self, cell: usize, range: Range<usize>) -> Option<Range<Anchor>> {
        let snapshot = &self.cells.get(cell)?.snapshot;
        (range.end <= snapshot.len())
            .then(|| snapshot.anchor_before(range.start)..snapshot.anchor_after(range.end))
    }

    fn location_in_cell(&self, location: Location, cx: &App) -> Option<Location> {
        if self.package.as_ref()?.file != location.buffer {
            return Some(location);
        }
        let (cell, range) = self.range_in_cell(&location.range, cx)?;
        Some(Location {
            buffer: self.cells.get(cell)?.buffer.clone(),
            range,
        })
    }

    fn publish_diagnostics(&mut self, cx: &mut Context<Self>) {
        let Some(package) = &self.package else {
            return;
        };
        let file = package.file.clone();
        self.published.extend(
            self.servers(&file, cx)
                .iter()
                .map(|server| server.server_id()),
        );
        let mut by_server = Vec::new();
        for server_id in &self.published {
            if *server_id == BALANCE_CHECK {
                continue;
            }
            let file = file.read(cx);
            let mut by_cell = HashMap::<usize, Vec<_>>::default();
            for entry in file.buffer_diagnostics(Some(*server_id)) {
                let range = entry.range.start.to_offset(file)..entry.range.end.to_offset(file);
                if let Some((cell, range)) = self.source.clipped_range_in_cell(range)
                    && let Some(range) = self.anchors(cell, range)
                {
                    by_cell
                        .entry(cell)
                        .or_default()
                        .push(DiagnosticEntry::new(range, entry.diagnostic.clone()));
                }
            }
            by_server.push((*server_id, by_cell));
        }
        for (server_id, by_cell) in by_server {
            self.publish(server_id, by_cell, cx);
        }
    }

    fn publish_unbalanced(&mut self, cx: &mut Context<Self>) {
        let mut by_cell = HashMap::<usize, Vec<_>>::default();
        for (group_id, problem) in self.source.unbalanced.iter().enumerate() {
            let Some(range) = self.anchors(problem.cell, problem.range.clone()) else {
                continue;
            };
            by_cell
                .entry(problem.cell)
                .or_default()
                .push(DiagnosticEntry::new(
                    range,
                    Diagnostic {
                        severity: DiagnosticSeverity::ERROR,
                        message: problem.message.into(),
                        group_id,
                        is_primary: true,
                        ..Diagnostic::default()
                    },
                ));
        }
        self.published.insert(BALANCE_CHECK);
        self.publish(BALANCE_CHECK, by_cell, cx);
    }

    fn publish(
        &self,
        server_id: LanguageServerId,
        mut by_cell: HashMap<usize, Vec<DiagnosticEntry<Anchor>>>,
        cx: &mut App,
    ) {
        for (index, cell) in self.cells.iter().enumerate() {
            let entries = by_cell.remove(&index).unwrap_or_default();
            cell.buffer.update(cx, |buffer, cx| {
                if entries.is_empty() && buffer.buffer_diagnostics(Some(server_id)).is_empty() {
                    return;
                }
                let snapshot = buffer.snapshot();
                let entries = entries.into_iter().map(|entry| {
                    entry.map_coordinates(|range| {
                        language::ToPointUtf16::to_point_utf16(&range.start, &snapshot)
                            ..language::ToPointUtf16::to_point_utf16(&range.end, &snapshot)
                    })
                });
                let diagnostics = DiagnosticSet::new(entries, &snapshot);
                buffer.update_diagnostics(server_id, diagnostics, cx);
            });
        }
    }

    /// Editors ask for inlay hints only about files in the project, so the cells are given
    /// theirs instead.
    fn update_inlay_hints(&mut self, invalidate: InvalidationStrategy, cx: &mut Context<Self>) {
        let Some(package) = &self.package else {
            return;
        };
        let file = package.file.clone();
        let requests = if LanguageSettings::for_buffer(file.read(cx), cx)
            .inlay_hints
            .enabled
        {
            let whole_file = Anchor::min_max_range_for_buffer(file.read(cx).remote_id());
            self.project
                .read(cx)
                .lsp_store()
                .update(cx, |lsp_store, cx| {
                    lsp_store.inlay_hints(invalidate, file, vec![whole_file], None, cx)
                })
        } else {
            HashMap::default()
        };
        self.inlay_hints_update = Some(cx.spawn(async move |this, cx| {
            let mut hints = Vec::new();
            for request in requests.into_values() {
                match request.await {
                    Ok(by_server) => hints.extend(by_server.into_values().flatten()),
                    // Shown again at the next pause in typing.
                    Err(error) => log::debug!("no inlay hints for the notebook: {error:#}"),
                }
            }
            this.update(cx, |this, cx| this.show_inlay_hints(hints, cx))
                .ok();
        }));
    }

    fn show_inlay_hints(&mut self, hints: Vec<(InlayId, InlayHint)>, cx: &mut Context<Self>) {
        let mut by_cell = HashMap::<usize, Vec<_>>::default();
        for (id, hint) in hints {
            if let Some((cell, range)) = self.range_in_cell(&(hint.position..hint.position), cx) {
                by_cell
                    .entry(cell)
                    .or_default()
                    .push((id, range.start, hint));
            }
        }
        for (index, cell) in self.cells.iter_mut().enumerate() {
            let hints = by_cell.remove(&index).unwrap_or_default();
            let shown = std::mem::replace(
                &mut cell.inlay_hints,
                hints.iter().map(|(id, ..)| *id).collect(),
            );
            if shown.is_empty() && hints.is_empty() {
                continue;
            }
            cell.editor
                .update(cx, |editor, cx| {
                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                    let hints = hints
                        .into_iter()
                        .filter_map(|(id, position, hint)| {
                            Some(Inlay::hint(id, snapshot.anchor_in_buffer(position)?, &hint))
                        })
                        .collect();
                    editor.splice_inlays(&shown, hints, cx);
                })
                .ok();
        }
    }

    /// Where to ask rust-analyzer about a position in a cell, if it is running.
    fn position_in_file(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Option<(Entity<Buffer>, Anchor)> {
        if self.file_in_use > 0 {
            return None;
        }
        let file = self.package.as_ref()?.file.clone();
        let cell = self.cell_index(buffer)?;
        let offset = position.to_offset(&self.cells.get(cell)?.snapshot);
        let offset = self.source.offset_in_file(cell, offset)?;
        if self.servers(&file, cx).is_empty() {
            return None;
        }
        let position = file.read(cx).anchor_before(offset);
        Some((file, position))
    }

    /// Runs an operation that edits the notebook's file, and makes the same edits in the
    /// cells. Edits to the user's other files are left in the transaction.
    fn edit_through_file(
        this: &WeakEntity<Self>,
        buffer: Entity<Buffer>,
        operation: impl FnOnce(
            &Entity<Project>,
            &Entity<Buffer>,
            &mut Context<Self>,
        ) -> Task<Result<ProjectTransaction>>
        + 'static,
        cx: &mut App,
    ) -> Task<Result<ProjectTransaction>> {
        let this = this.clone();
        cx.spawn(async move |cx| {
            let started = this.update(cx, |this, cx| {
                let file = this.package.as_ref()?.file.clone();
                if this.file_in_use > 0 {
                    return None;
                }
                let before = FileBeforeEdits {
                    version: file.read(cx).version(),
                    source: this.source.clone(),
                    cells: this
                        .cells
                        .iter()
                        .map(|cell| (cell.buffer.clone(), cell.snapshot.clone()))
                        .collect(),
                };
                this.file_in_use += 1;
                let project = this.project.clone();
                Some((operation(&project, &file, cx), file, before))
            })?;
            let Some((task, file, before)) = started else {
                anyhow::bail!("rust-analyzer is busy with this notebook");
            };
            let result = task.await;
            this.update(cx, |this, cx| {
                this.file_in_use -= 1;
                let result = result.and_then(|mut transaction| {
                    before.repeat_edits_in_cells(&file, &buffer, cx)?;
                    transaction.0.remove(&file);
                    Ok(transaction)
                });
                for cell in &mut this.cells {
                    cell.refresh(cx);
                }
                this.write_file(cx);
                result
            })?
        })
    }

    /// Finds where the name at a position in a cell is used, in cells and in other files.
    pub(super) fn references(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<Location>>> {
        let Some((file, position)) = self.position_in_file(buffer, position, cx) else {
            return Task::ready(Err(anyhow::anyhow!("rust-analyzer is not running yet")));
        };
        let locations = self
            .project
            .update(cx, |project, cx| project.references(&file, position, cx));
        cx.spawn(async move |this, cx| {
            let locations = locations.await?.unwrap_or_default();
            this.read_with(cx, |this, cx| {
                let cell = |location: &Location| this.cell_index(&location.buffer);
                let mut locations = locations
                    .into_iter()
                    .filter_map(|location| this.location_in_cell(location, cx))
                    .collect::<Vec<_>>();
                locations.sort_by_key(|location| {
                    let buffer = location.buffer.read(cx);
                    (
                        cell(location).unwrap_or(usize::MAX),
                        location.buffer.entity_id(),
                        location.range.start.to_offset(buffer),
                    )
                });
                locations
            })
        })
    }

    pub(super) fn reveal(
        &self,
        buffer: &Entity<Buffer>,
        range: Range<Point>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some(cell) = self
            .cell_index(buffer)
            .and_then(|index| self.cells.get(index))
        else {
            return false;
        };
        let (id, editor, notebook) = (cell.id.clone(), cell.editor.clone(), self.notebook.clone());
        window.defer(cx, move |window, cx| {
            notebook
                .update(cx, |notebook, cx| {
                    if let Some(index) = notebook.cell_order.iter().position(|cell| *cell == id) {
                        notebook.set_selected_index(index, true, window, cx);
                        cx.notify();
                    }
                })
                .ok();
            editor
                .update(cx, |editor, cx| {
                    window.focus(&editor.focus_handle(cx), cx);
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([range.start..range.start])
                    });
                })
                .ok();
        });
        true
    }
}

struct FileBeforeEdits {
    version: Version,
    source: NotebookSource,
    cells: Vec<(Entity<Buffer>, BufferSnapshot)>,
}

impl FileBeforeEdits {
    /// Edits all the cells or, if some of the edits belong to no cell, none of them.
    fn repeat_edits_in_cells(
        &self,
        file: &Entity<Buffer>,
        asked_from: &Entity<Buffer>,
        cx: &mut App,
    ) -> Result<()> {
        let mut edits_by_cell = HashMap::<usize, Vec<(Range<Anchor>, String)>>::default();
        {
            let file = file.read(cx);
            for edit in file.edits_since::<usize>(&self.version) {
                let text = file.text_for_range(edit.new.clone()).collect::<String>();
                let (cell, range, text) = match self.source.range_in_cell(edit.old.clone()) {
                    Some((cell, range)) => (cell, range, text),
                    // An import goes to the top of the file, which is not in any cell.
                    None if edit.old.is_empty() && text.trim_start().starts_with("use ") => {
                        let cell = self
                            .cells
                            .iter()
                            .position(|(buffer, _)| buffer == asked_from)
                            .context("the cell was deleted")?;
                        let code_start = source::code_start(&self.cells[cell].1.text());
                        (cell, code_start..code_start, format!("{}\n", text.trim()))
                    }
                    None => anyhow::bail!("this would change code that is not in any cell"),
                };
                let snapshot = &self.cells.get(cell).context("the cell was deleted")?.1;
                edits_by_cell.entry(cell).or_default().push((
                    snapshot.anchor_after(range.start)..snapshot.anchor_before(range.end),
                    text,
                ));
            }
        }
        for (cell, edits) in edits_by_cell {
            let Some((buffer, _)) = self.cells.get(cell) else {
                continue;
            };
            buffer.update(cx, |buffer, cx| {
                buffer.finalize_last_transaction();
                buffer.start_transaction();
                buffer.edit(edits, None, cx);
                buffer.end_transaction(cx);
                buffer.finalize_last_transaction();
            });
        }
        Ok(())
    }
}

fn packages_folder() -> PathBuf {
    paths::data_dir().join("notebook_analysis")
}

impl NotebookEditor {
    pub(super) fn analyze_cells(&self, cx: &mut Context<Self>) {
        let cells = self
            .cell_order
            .iter()
            .filter_map(|id| {
                let Cell::Code(cell) = self.cell_map.get(id)? else {
                    return None;
                };
                let editor = cell.read(cx).editor().clone();
                let buffer = editor.read(cx).buffer().read(cx).as_singleton()?;
                Some((id.clone(), editor, buffer))
            })
            .collect();
        self.rust_analysis
            .update(cx, |analysis, cx| analysis.set_cells(cells, cx));
    }

    pub(super) fn provide_intelligence(&self, editor: &Entity<Editor>, cx: &mut Context<Self>) {
        let provider = Rc::new(CellIntelligence {
            analysis: self.rust_analysis.downgrade(),
            kernel: KernelIntelligence::new(cx.weak_entity()),
        });
        editor.update(cx, |editor, _| {
            editor.set_completion_provider(Some(provider.clone()));
            editor.set_semantics_provider(Some(provider.clone()));
            editor.set_code_action_provider(provider);
        });
        self.connect_to_workspace(editor, cx);
    }

    /// Editors open definitions and apply refactorings through their workspace, which a
    /// cell's editor is never added to.
    fn connect_to_workspace(&self, editor: &Entity<Editor>, cx: &mut Context<Self>) {
        let Some((workspace, window)) = self.workspace.clone() else {
            return;
        };
        let editor = editor.downgrade();
        // Cells are also created while the workspace is being updated.
        cx.defer(move |cx| {
            window
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        editor.update(cx, |editor, cx| {
                            Item::added_to_workspace(editor, workspace, window, cx)
                        })
                    })
                })
                .ok();
        });
    }

    pub(super) fn connect_cells_to_workspace(
        &mut self,
        workspace: WeakEntity<Workspace>,
        window: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) {
        self.workspace = Some((workspace, window));
        for cell in self.cell_map.values() {
            if let Cell::Code(cell) = cell {
                self.connect_to_workspace(&cell.read(cx).editor().clone(), cx);
            }
        }
    }
}

struct CellIntelligence {
    analysis: WeakEntity<RustAnalysis>,
    kernel: KernelIntelligence,
}

impl CellIntelligence {
    /// Asks rust-analyzer about a position in a cell. `None` if it cannot be asked.
    fn ask<T: 'static>(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        request: impl FnOnce(&mut Project, &Entity<Buffer>, Anchor, &mut Context<Project>) -> Task<T>
        + 'static,
        cx: &mut App,
    ) -> Task<Option<T>> {
        let analysis = self.analysis.clone();
        let buffer = buffer.clone();
        // Editors ask while handling an edit. By the time this runs, the file has the edit
        // and rust-analyzer has been told of it.
        cx.spawn(async move |cx| {
            let task = analysis
                .update(cx, |analysis, cx| {
                    let (file, position) = analysis.position_in_file(&buffer, position, cx)?;
                    Some(
                        analysis
                            .project
                            .update(cx, |project, cx| request(project, &file, position, cx)),
                    )
                })
                .ok()??;
            Some(task.await)
        })
    }

    fn file(&self, cx: &App) -> Option<Entity<Buffer>> {
        let analysis = self.analysis.upgrade()?;
        Some(analysis.read(cx).package.as_ref()?.file.clone())
    }
}

impl RustAnalysis {
    fn completion_in_cell(
        &self,
        mut completion: Completion,
        cell: usize,
        cx: &App,
    ) -> Option<Completion> {
        let move_range = |range: &Range<Anchor>| {
            let (found, range) = self.range_in_cell(range, cx)?;
            (found == cell).then_some(range)
        };
        completion.replace_range = move_range(&completion.replace_range)?;
        if let Some(start) = completion.match_start {
            completion.match_start = Some(move_range(&(start..start))?.start);
        }
        if let CompletionSource::Lsp {
            insert_range: Some(range),
            ..
        } = &mut completion.source
        {
            *range = move_range(range)?;
        }
        Some(completion)
    }
}

impl CompletionProvider for CellIntelligence {
    fn completions(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        trigger: CompletionContext,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<Result<Vec<CompletionResponse>>> {
        if let Some(crates) = crate_search::completions(buffer, position, cx) {
            return crates;
        }
        let kernel = self.kernel.clone();
        let analysis = self.analysis.clone();
        let from_analyzer = self.ask(
            buffer,
            position,
            {
                let trigger = trigger.clone();
                move |project, file, position, cx| project.completions(file, position, trigger, cx)
            },
            cx,
        );
        let buffer = buffer.clone();
        cx.spawn_in(window, async move |editor, cx| {
            let responses = from_analyzer
                .await
                .and_then(|responses| responses.log_err())
                .unwrap_or_default();
            let responses = analysis.read_with(cx, |analysis, cx| {
                let Some(cell) = analysis.cell_index(&buffer) else {
                    return Vec::new();
                };
                responses
                    .into_iter()
                    .map(|response| CompletionResponse {
                        completions: response
                            .completions
                            .into_iter()
                            .filter_map(|completion| {
                                analysis.completion_in_cell(completion, cell, cx)
                            })
                            .collect(),
                        ..response
                    })
                    .filter(|response| !response.completions.is_empty())
                    .collect::<Vec<_>>()
            })?;
            if !responses.is_empty() {
                return Ok(responses);
            }
            editor
                .update_in(cx, |_, window, cx| {
                    kernel.completions(&buffer, position, trigger, window, cx)
                })?
                .await
        })
    }

    fn resolve_completions(
        &self,
        _buffer: Entity<Buffer>,
        completion_indices: Vec<usize>,
        completions: Rc<RefCell<Box<[Completion]>>>,
        cx: &mut Context<Editor>,
    ) -> Task<Result<bool>> {
        let (Some(file), Some(analysis)) = (self.file(cx), self.analysis.upgrade()) else {
            return Task::ready(Ok(false));
        };
        let lsp_store = analysis.read(cx).project.read(cx).lsp_store();
        lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.resolve_completions(file, completion_indices, completions, cx)
        })
    }

    fn apply_additional_edits_for_completion(
        &self,
        buffer: Entity<Buffer>,
        completions: Rc<RefCell<Box<[Completion]>>>,
        completion_index: usize,
        _push_to_history: bool,
        _all_commit_ranges: Vec<Range<Anchor>>,
        cx: &mut Context<Editor>,
    ) -> Task<Result<Option<language::Transaction>>> {
        if completions
            .borrow()
            .get(completion_index)
            .is_none_or(|completion| completion.source.server_id().is_none())
        {
            return Task::ready(Ok(None));
        }
        let edits = RustAnalysis::edit_through_file(
            &self.analysis,
            buffer,
            move |project, file, cx| {
                let lsp_store = project.read(cx).lsp_store();
                let edits = lsp_store.update(cx, |lsp_store, cx| {
                    lsp_store.apply_additional_edits_for_completion(
                        file.clone(),
                        completions,
                        completion_index,
                        false,
                        Vec::new(),
                        cx,
                    )
                });
                cx.spawn(async move |_, _| {
                    edits.await?;
                    Ok(ProjectTransaction::default())
                })
            },
            cx,
        );
        cx.spawn(async move |_, _| {
            edits.await?;
            // The edits are already in the cell's undo history.
            Ok(None)
        })
    }

    fn is_completion_trigger(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        text: &str,
        trigger_in_words: bool,
        cx: &mut Context<Editor>,
    ) -> bool {
        if let Some(is_trigger) = crate_search::is_trigger(buffer.read(cx), position, text) {
            return is_trigger;
        }
        self.kernel
            .is_completion_trigger(buffer, position, text, trigger_in_words, cx)
    }
}

impl SemanticsProvider for CellIntelligence {
    fn hover(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Option<Task<Option<Vec<Hover>>>> {
        let from_analyzer = self.ask(
            buffer,
            position,
            |project, file, position, cx| project.hover(file, position, cx),
            cx,
        );
        let analysis = self.analysis.clone();
        let kernel = self.kernel.clone();
        let buffer = buffer.clone();
        Some(cx.spawn(async move |cx| {
            let hovers = from_analyzer.await.flatten().unwrap_or_default();
            if hovers.iter().any(|hover| !hover.is_empty()) {
                return analysis
                    .read_with(cx, |analysis, cx| {
                        hovers
                            .into_iter()
                            .map(|hover| Hover {
                                range: hover
                                    .range
                                    .and_then(|range| Some(analysis.range_in_cell(&range, cx)?.1)),
                                ..hover
                            })
                            .collect()
                    })
                    .ok();
            }
            cx.update(|cx| kernel.hover(&buffer, position, cx))?.await
        }))
    }

    fn signature_help(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Option<Task<Option<Vec<SignatureHelp>>>> {
        let help = self.ask(
            buffer,
            position,
            |project, file, position, cx| {
                project.lsp_store().update(cx, |lsp_store, cx| {
                    lsp_store.signature_help(file, position, cx)
                })
            },
            cx,
        );
        Some(cx.spawn(async move |_| help.await.flatten()))
    }

    fn reveal_range(
        &self,
        buffer: &Entity<Buffer>,
        range: Range<Point>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        self.analysis
            .update(cx, |analysis, cx| {
                analysis.reveal(buffer, range, window, cx)
            })
            .unwrap_or(false)
    }

    fn document_highlights(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Option<Task<Result<Vec<DocumentHighlight>>>> {
        let highlights = self.ask(
            buffer,
            position,
            |project, file, position, cx| project.document_highlights(file, position, cx),
            cx,
        );
        let analysis = self.analysis.clone();
        let buffer = buffer.clone();
        Some(cx.spawn(async move |cx| {
            let highlights = highlights.await.transpose()?.unwrap_or_default();
            analysis.read_with(cx, |analysis, cx| {
                let asked_from = analysis.cell_index(&buffer);
                highlights
                    .into_iter()
                    .filter_map(|highlight| {
                        let (cell, range) = analysis.range_in_cell(&highlight.range, cx)?;
                        (Some(cell) == asked_from).then_some(DocumentHighlight {
                            range,
                            kind: highlight.kind,
                        })
                    })
                    .collect()
            })
        }))
    }

    fn definitions(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        kind: GotoDefinitionKind,
        cx: &mut App,
    ) -> Option<Task<Result<Option<Vec<LocationLink>>>>> {
        let links = self.ask(
            buffer,
            position,
            move |project, file, position, cx| match kind {
                GotoDefinitionKind::Symbol => project.definitions(file, position, cx),
                GotoDefinitionKind::Declaration => project.declarations(file, position, cx),
                GotoDefinitionKind::Type => project.type_definitions(file, position, cx),
                GotoDefinitionKind::Implementation => project.implementations(file, position, cx),
            },
            cx,
        );
        let analysis = self.analysis.clone();
        Some(cx.spawn(async move |cx| {
            let Some(links) = links.await.transpose()?.flatten() else {
                return Ok(None);
            };
            analysis.read_with(cx, |analysis, cx| {
                Some(
                    links
                        .into_iter()
                        .filter_map(|link| {
                            Some(LocationLink {
                                origin: link
                                    .origin
                                    .and_then(|origin| analysis.location_in_cell(origin, cx)),
                                target: analysis.location_in_cell(link.target, cx)?,
                            })
                        })
                        .collect(),
                )
            })
        }))
    }

    fn range_for_rename(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Task<Result<Option<RenameTarget>>> {
        let response = self.ask(
            buffer,
            position,
            |project, file, position, cx| project.prepare_rename(file.clone(), position, cx),
            cx,
        );
        let analysis = self.analysis.clone();
        cx.spawn(async move |cx| {
            let Some(PrepareRenameResponse::Success {
                range,
                language_server_id,
            }) = response.await.transpose()?
            else {
                return Ok(None);
            };
            analysis.read_with(cx, |analysis, cx| {
                let (_, range) = analysis.range_in_cell(&range, cx)?;
                Some(RenameTarget::new(range, language_server_id))
            })
        })
    }

    fn perform_rename(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        new_name: String,
        language_server_id: Option<LanguageServerId>,
        cx: &mut App,
    ) -> Option<Task<Result<ProjectTransaction>>> {
        let (_, position) = self
            .analysis
            .update(cx, |analysis, cx| {
                analysis.position_in_file(buffer, position, cx)
            })
            .ok()??;
        Some(RustAnalysis::edit_through_file(
            &self.analysis,
            buffer.clone(),
            move |project, file, cx| {
                project.update(cx, |project, cx| {
                    project.perform_rename(file.clone(), position, new_name, language_server_id, cx)
                })
            },
            cx,
        ))
    }

    fn inline_values(
        &self,
        _: Entity<Buffer>,
        _: Range<Anchor>,
        _: &mut App,
    ) -> Option<Task<Result<Vec<InlayHint>>>> {
        None
    }

    fn applicable_inlay_chunks(
        &self,
        _: &Entity<Buffer>,
        _: &[Range<Anchor>],
        _: &mut App,
    ) -> Vec<Range<BufferRow>> {
        Vec::new()
    }

    fn invalidate_inlay_hints(&self, _: &HashSet<BufferId>, _: &mut App) {}

    fn inlay_hints(
        &self,
        _: InvalidationStrategy,
        _: Entity<Buffer>,
        _: Vec<Range<Anchor>>,
        _: Option<(Version, HashSet<Range<BufferRow>>)>,
        _: &mut App,
    ) -> Option<HashMap<Range<BufferRow>, Task<Result<CacheInlayHints>>>> {
        None
    }

    fn semantic_tokens(
        &self,
        _: Entity<Buffer>,
        _: &mut App,
    ) -> Option<Shared<Task<std::result::Result<BufferSemanticTokens, Arc<anyhow::Error>>>>> {
        None
    }

    fn supports_inlay_hints(&self, _: &Entity<Buffer>, _: &mut App) -> bool {
        false
    }

    fn supports_semantic_tokens(&self, _: &Entity<Buffer>, _: &mut App) -> bool {
        false
    }
}

impl CodeActionProvider for CellIntelligence {
    fn id(&self) -> Arc<str> {
        "notebook".into()
    }

    fn code_actions(
        &self,
        buffer: &Entity<Buffer>,
        range: Range<Anchor>,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<CodeAction>>> {
        let analysis = self.analysis.clone();
        let buffer = buffer.clone();
        cx.spawn(async move |cx| {
            let actions = analysis.update(cx, |analysis, cx| {
                let (file, start) = analysis.position_in_file(&buffer, range.start, cx)?;
                let (_, end) = analysis.position_in_file(&buffer, range.end, cx)?;
                Some(analysis.project.update(cx, |project, cx| {
                    project.code_actions(&file, start..end, None, cx)
                }))
            })?;
            match actions {
                Some(actions) => Ok(actions.await?.unwrap_or_default()),
                None => Ok(Vec::new()),
            }
        })
    }

    fn apply_code_action(
        &self,
        buffer: Entity<Buffer>,
        action: CodeAction,
        push_to_history: bool,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<ProjectTransaction>> {
        RustAnalysis::edit_through_file(
            &self.analysis,
            buffer,
            move |project, file, cx| {
                project.update(cx, |project, cx| {
                    project.apply_code_action(file.clone(), action, push_to_history, cx)
                })
            },
            cx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::autosave::tests::open_in_workspace;
    use super::super::disk_sync::tests::{cell_editor, edit_cell, notebook_json, sources};
    use super::*;
    use futures::{FutureExt as _, StreamExt as _, channel::mpsc::UnboundedReceiver};
    use gpui::{TestAppContext, VisualTestContext};
    use language::{FakeLspAdapter, ToPointUtf16 as _, rust_lang};
    use lsp::FakeLanguageServer;
    use project::trusted_worktrees::PathTrust;
    use serde_json::json;

    fn capabilities() -> lsp::ServerCapabilities {
        serde_json::from_value(json!({
            "textDocumentSync": { "openClose": true, "change": 2, "save": true },
            "completionProvider": { "triggerCharacters": ["."] },
            "definitionProvider": true,
            "renameProvider": true,
            "referencesProvider": true,
            "workspace": {
                "workspaceFolders": { "supported": true, "changeNotifications": true }
            }
        }))
        .unwrap()
    }

    /// Opens a notebook and then makes its cells Rust, which starts the fake server.
    async fn open_rust<'a>(
        sources: &[&str],
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<Project>,
        Entity<NotebookEditor>,
        UnboundedReceiver<FakeLanguageServer>,
        &'a mut VisualTestContext,
    ) {
        let (_, project, notebook, cx) = open_in_workspace(notebook_json(sources, true), cx).await;
        let servers = register_server(&project, cx);
        make_rust(&notebook, cx);
        (project, notebook, servers, cx)
    }

    fn register_server(
        project: &Entity<Project>,
        cx: &mut VisualTestContext,
    ) -> UnboundedReceiver<FakeLanguageServer> {
        project.read_with(cx, |project, _| {
            project.languages().add(rust_lang());
            project.languages().register_fake_lsp(
                "Rust",
                FakeLspAdapter {
                    name: "rust-analyzer",
                    capabilities: capabilities(),
                    ..FakeLspAdapter::default()
                },
            )
        })
    }

    fn make_rust(notebook: &Entity<NotebookEditor>, cx: &mut VisualTestContext) {
        let count = notebook.read_with(cx, |notebook, _| notebook.cell_order.len());
        for index in 0..count {
            cell_buffer(notebook, index, cx)
                .update(cx, |buffer, cx| buffer.set_language(Some(rust_lang()), cx));
        }
        cx.run_until_parked();
    }

    fn cell_buffer(
        notebook: &Entity<NotebookEditor>,
        index: usize,
        cx: &VisualTestContext,
    ) -> Entity<Buffer> {
        cell_editor(notebook, index, cx)
            .read_with(cx, |editor, cx| editor.buffer().read(cx).as_singleton())
            .unwrap()
    }

    fn file(notebook: &Entity<NotebookEditor>, cx: &VisualTestContext) -> (lsp::Uri, String) {
        notebook.read_with(cx, |notebook, cx| {
            let package = notebook.rust_analysis.read(cx).package.as_ref().unwrap();
            let path = package.folder.join("src").join("main.rs");
            (
                lsp::Uri::from_file_path(path).unwrap(),
                package.file.read(cx).text(),
            )
        })
    }

    fn manifest(notebook: &Entity<NotebookEditor>, cx: &VisualTestContext) -> String {
        notebook.read_with(cx, |notebook, cx| {
            let analysis = notebook.rust_analysis.read(cx);
            analysis.package.as_ref().unwrap().manifest.clone()
        })
    }

    /// The range of the only occurrence of a text in the notebook's file.
    fn range_of(text: &str, file: &str) -> lsp::Range {
        assert_eq!(file.matches(text).count(), 1, "{text:?} in {file}");
        let start = file.find(text).unwrap();
        let rope = language::Rope::from(file);
        language::range_to_lsp(
            rope.offset_to_point_utf16(start)..rope.offset_to_point_utf16(start + text.len()),
        )
        .unwrap()
    }

    fn report(server: &FakeLanguageServer, uri: &lsp::Uri, problems: &[(lsp::Range, &str)]) {
        server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
            uri: uri.clone(),
            version: None,
            diagnostics: problems
                .iter()
                .map(|(range, message)| lsp::Diagnostic {
                    range: *range,
                    severity: Some(lsp::DiagnosticSeverity::ERROR),
                    message: lsp::DiagnosticMessage::String(message.to_string()),
                    ..Default::default()
                })
                .collect(),
        });
    }

    fn squiggles(
        notebook: &Entity<NotebookEditor>,
        index: usize,
        cx: &mut VisualTestContext,
    ) -> Vec<(String, String)> {
        cell_buffer(notebook, index, cx).read_with(cx, |buffer, _| {
            buffer
                .snapshot()
                .diagnostics_in_range::<_, usize>(0..buffer.len(), false)
                .map(|entry| {
                    (
                        buffer.text_for_range(entry.range).collect(),
                        entry.diagnostic.message.to_string(),
                    )
                })
                .collect()
        })
    }

    fn pair(text: &str, message: &str) -> (String, String) {
        (text.to_string(), message.to_string())
    }

    #[gpui::test]
    async fn test_problems_are_shown_in_the_cell_they_are_in(cx: &mut TestAppContext) {
        let (_, notebook, mut servers, cx) =
            open_rust(&["let é = \"🦀\"; let one = 1;", "let two: u8 = one;"], cx).await;
        let server = servers.next().await.unwrap();
        cx.run_until_parked();
        let (uri, text) = file(&notebook, cx);
        report(
            &server,
            &uri,
            &[
                (range_of("one = 1", &text), "unused"),
                (range_of("u8", &text), "mismatched"),
                (range_of("fn main", &text), "about generated code"),
            ],
        );
        cx.run_until_parked();
        assert_eq!(squiggles(&notebook, 0, cx), [pair("one = 1", "unused")]);
        assert_eq!(squiggles(&notebook, 1, cx), [pair("u8", "mismatched")]);

        // Cells before the one with the problem can change without moving the squiggle.
        edit_cell(&notebook, 0, "// longer than before\nlet one = 1;", cx);
        cx.run_until_parked();
        assert_eq!(squiggles(&notebook, 1, cx), [pair("u8", "mismatched")]);

        report(&server, &uri, &[]);
        cx.run_until_parked();
        assert!(squiggles(&notebook, 0, cx).is_empty());
        assert!(squiggles(&notebook, 1, cx).is_empty());
    }

    #[gpui::test]
    async fn test_an_unclosed_brace_is_reported_in_its_own_cell(cx: &mut TestAppContext) {
        let (_, notebook, _servers, cx) = open_rust(&["fn f() {", "let one = 1;"], cx).await;
        cx.executor().advance_clock(CHECK_DELAY);
        cx.run_until_parked();
        let problems = squiggles(&notebook, 0, cx);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].0, "{");
        assert!(squiggles(&notebook, 1, cx).is_empty());

        edit_cell(&notebook, 0, "fn f() {}", cx);
        cx.executor().advance_clock(CHECK_DELAY);
        cx.run_until_parked();
        assert!(squiggles(&notebook, 0, cx).is_empty());
    }

    #[gpui::test]
    async fn test_completions_know_cells_that_were_not_run(cx: &mut TestAppContext) {
        let (_, notebook, mut servers, cx) =
            open_rust(&["let numbers = vec![1];", "numbers"], cx).await;
        let server = servers.next().await.unwrap();
        let mut asked =
            server.set_request_handler::<lsp::request::Completion, _, _>(|params, _| async move {
                let position = params.text_document_position.position;
                Ok(Some(lsp::CompletionResponse::Array(vec![
                    lsp::CompletionItem {
                        label: "push".into(),
                        text_edit: Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit::new(
                            lsp::Range::new(position, position),
                            "push".into(),
                        ))),
                        ..Default::default()
                    },
                ])))
            });
        cell_editor(&notebook, 1, cx).update_in(cx, |editor, window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            editor.move_to_end(&Default::default(), window, cx);
            editor.handle_input(".", window, cx);
        });
        asked.next().await.unwrap();
        cx.run_until_parked();
        cell_editor(&notebook, 1, cx)
            .update_in(cx, |editor, window, cx| {
                editor.confirm_completion(&Default::default(), window, cx)
            })
            .unwrap()
            .await
            .unwrap();
        assert_eq!(
            sources(&notebook, cx),
            ["let numbers = vec![1];", "numbers.push"]
        );
    }

    async fn rename(
        notebook: &Entity<NotebookEditor>,
        server: &FakeLanguageServer,
        ranges: Vec<lsp::Range>,
        cx: &mut VisualTestContext,
    ) -> Result<ProjectTransaction> {
        let (uri, _) = file(notebook, cx);
        server.set_request_handler::<lsp::request::Rename, _, _>(move |params, _| {
            let edits = ranges
                .iter()
                .map(|range| lsp::TextEdit::new(*range, params.new_name.clone()))
                .collect();
            let changes = [(uri.clone(), edits)].into_iter().collect();
            async move { Ok(Some(lsp::WorkspaceEdit::new(changes))) }
        });
        let buffer = cell_buffer(notebook, 0, cx);
        cell_editor(notebook, 0, cx)
            .update(cx, |editor, cx| {
                let position = buffer.read(cx).anchor_before(4);
                editor
                    .semantics_provider()
                    .unwrap()
                    .perform_rename(&buffer, position, "two".into(), None, cx)
                    .unwrap()
            })
            .await
    }

    #[gpui::test]
    async fn test_rename_changes_every_cell_or_none(cx: &mut TestAppContext) {
        let (_, notebook, mut servers, cx) = open_rust(&["let one = 1;", "print(one);"], cx).await;
        let server = servers.next().await.unwrap();
        cx.run_until_parked();
        let (_, text) = file(&notebook, cx);
        let inside = |outer: &str| {
            let mut range = range_of(outer, &text);
            range.start.character = range.end.character - 3;
            range
        };
        let in_cells = vec![inside("let one"), inside("(one")];

        let mut with_generated_code = in_cells.clone();
        with_generated_code.push(range_of("main", &text));
        rename(&notebook, &server, with_generated_code, cx)
            .await
            .unwrap_err();
        assert_eq!(sources(&notebook, cx), ["let one = 1;", "print(one);"]);
        assert_eq!(file(&notebook, cx).1, text);

        let transaction = rename(&notebook, &server, in_cells, cx).await.unwrap();
        // The hidden file would otherwise be opened in a tab.
        assert!(transaction.0.is_empty());
        cx.run_until_parked();
        assert_eq!(sources(&notebook, cx), ["let two = 1;", "print(two);"]);
        assert!(file(&notebook, cx).1.contains("print(two);"));
    }

    #[gpui::test]
    async fn test_a_definition_in_another_cell_is_found_there(cx: &mut TestAppContext) {
        let (_, notebook, mut servers, cx) = open_rust(&["let one = 1;", "print(one);"], cx).await;
        let server = servers.next().await.unwrap();
        cx.run_until_parked();
        let (uri, text) = file(&notebook, cx);
        let target = range_of("one = 1", &text);
        server.set_request_handler::<lsp::request::GotoDefinition, _, _>(move |_, _| {
            let location = lsp::Location::new(uri.clone(), target);
            async move { Ok(Some(lsp::GotoDefinitionResponse::Scalar(location))) }
        });
        let buffer = cell_buffer(&notebook, 1, cx);
        let links = cell_editor(&notebook, 1, cx)
            .update(cx, |editor, cx| {
                let position = buffer.read(cx).anchor_before(7);
                editor
                    .semantics_provider()
                    .unwrap()
                    .definitions(&buffer, position, GotoDefinitionKind::Symbol, cx)
                    .unwrap()
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target.buffer, cell_buffer(&notebook, 0, cx));
        let start = links[0].target.buffer.read_with(cx, |buffer, _| {
            links[0].target.range.start.to_point_utf16(buffer).column
        });
        assert_eq!(start, 4);
    }

    #[gpui::test]
    async fn test_a_half_typed_dependency_is_not_fetched(cx: &mut TestAppContext) {
        let (_, notebook, _servers, cx) = open_rust(&[":dep itoa = \"1\"", ""], cx).await;
        assert!(manifest(&notebook, cx).contains("itoa"));

        edit_cell(&notebook, 1, ":dep ran", cx);
        cx.executor().advance_clock(CHECK_DELAY);
        cx.run_until_parked();
        assert!(!manifest(&notebook, cx).contains("ran"));

        edit_cell(&notebook, 1, ":dep rand", cx);
        notebook.update(cx, |notebook, cx| {
            let id = notebook.cell_order[1].clone();
            notebook
                .rust_analysis
                .update(cx, |analysis, cx| analysis.cell_was_run(&id, cx));
        });
        cx.run_until_parked();
        let manifest = manifest(&notebook, cx);
        assert!(
            manifest.contains("rand") && manifest.contains("itoa"),
            "{manifest}"
        );
    }

    #[gpui::test]
    async fn test_nothing_starts_in_a_folder_that_is_not_trusted(cx: &mut TestAppContext) {
        let (_, project, notebook, cx) =
            open_in_workspace(notebook_json(&[":dep itoa", "1"], true), cx).await;
        let mut servers = register_server(&project, cx);
        let worktree_store = project.read_with(cx, |project, _| project.worktree_store());
        cx.update(|_, cx| {
            project::trusted_worktrees::init(HashMap::default(), cx);
            project::trusted_worktrees::track_worktree_trust(
                worktree_store.clone(),
                None,
                None,
                None,
                cx,
            );
        });
        make_rust(&notebook, cx);
        assert!(servers.next().now_or_never().is_none());
        let started = |cx: &VisualTestContext| {
            notebook.read_with(cx, |notebook, cx| {
                notebook.rust_analysis.read(cx).package.is_some()
            })
        };
        assert!(!started(cx));

        cx.update(|_, cx| {
            let worktree_id = notebook
                .read(cx)
                .notebook_item
                .read(cx)
                .project_path
                .worktree_id;
            TrustedWorktrees::try_get_global(cx)
                .unwrap()
                .update(cx, |trusted_worktrees, cx| {
                    trusted_worktrees.trust(
                        &worktree_store,
                        [PathTrust::Worktree(worktree_id)].into_iter().collect(),
                        cx,
                    )
                });
        });
        cx.run_until_parked();
        assert!(started(cx));
        servers.next().await.unwrap();
    }

    #[gpui::test]
    async fn test_a_server_of_the_users_own_code_is_shared(cx: &mut TestAppContext) {
        let (fs, project, notebook, cx) =
            open_in_workspace(notebook_json(&["let one = 1;"], true), cx).await;
        fs.insert_file(util::path!("/notebooks/lib.rs"), b"fn f() {}".to_vec())
            .await;
        let mut servers = register_server(&project, cx);
        let _own_code = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(util::path!("/notebooks/lib.rs"), cx)
            })
            .await
            .unwrap();
        let mut server = servers.next().await.unwrap();
        cx.run_until_parked();

        make_rust(&notebook, cx);
        assert!(servers.next().now_or_never().is_none());
        let (uri, _) = file(&notebook, cx);
        // The first folder the server is told of is the user's own.
        let mut added = Vec::new();
        while !added
            .iter()
            .any(|folder: &lsp::WorkspaceFolder| uri.as_str().starts_with(folder.uri.as_str()))
        {
            added = server
                .receive_notification::<lsp::notification::DidChangeWorkspaceFolders>()
                .await
                .event
                .added;
        }

        // This is when rust-analyzer has Cargo check the code.
        edit_cell(&notebook, 0, "let two = 2;", cx);
        cx.executor().advance_clock(CHECK_DELAY);
        cx.run_until_parked();
        let saved = server
            .receive_notification::<lsp::notification::DidSaveTextDocument>()
            .await;
        assert_eq!(saved.text_document.uri, uri);
    }

    #[gpui::test]
    async fn test_other_languages_start_nothing(cx: &mut TestAppContext) {
        let (_, project, notebook, cx) =
            open_in_workspace(notebook_json(&["print(1)"], true), cx).await;
        let mut servers = register_server(&project, cx);
        edit_cell(&notebook, 0, "print(2)", cx);
        cx.run_until_parked();
        assert!(servers.next().now_or_never().is_none());
        notebook.read_with(cx, |notebook, cx| {
            assert!(notebook.rust_analysis.read(cx).package.is_none());
        });
    }
}
