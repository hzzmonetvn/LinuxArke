//! Linux glue: `LinuxShell` (`Shell` impl) and the Linux implementations of `platform::sys`,
//! `takeover`, `tray`, `http`, `hotkey`, and `context_menu`.

pub(crate) mod pipe;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rust_i18n::t;

use crate::shell::{
    ClipboardFiles, FileOp, KnownFolder, OpOutcome, OpProgress, Place, PlaceKind, PutBack,
    RecycledItem, SettledOp, Shell, ShellError, ShellMenu, Undo, WindowRef,
};

pub(crate) use arke_platform::linux::desktop::{
    animations_enabled, background_work_ok, connection_metered, double_click_time,
    keyboard_cues_always, mouse_hover_time, pointer_is_touch_or_pen, shutting_down,
    supports_mica, system_accent, system_display_locale, text_locale, ui_locale,
    user_locale_name,
};
pub(crate) use arke_platform::linux::drives::{
    fixed_drive_roots, is_network_path, network_drive_roots,
};
pub(crate) use arke_platform::linux::fileops::file_in_use;
pub(crate) use arke_platform::linux::http;
pub(crate) use arke_platform::linux::process::{
    allow_foreground, as_background_helper, attach_parent_console, cap_working_set,
    end_with_arke, has_visible_window, lift_working_set_cap, lower_io_priority, memory_use,
    on_crash, process_running, set_background_priority, set_memory_priority_low,
    set_thread_background_priority, trim_working_set, wait_for_process, without_any_console,
    without_console,
};
pub(crate) use arke_remote::creds::NoSecrets as SystemSecrets;

/// Stub portable-device provider (`Wpd` replacement on Linux).
pub(crate) struct SystemPortable;

impl SystemPortable {
    pub(crate) const fn new() -> Self {
        Self
    }
}

impl arke_remote::mtp::Portable for SystemPortable {
    fn devices(&self) -> arke_remote::RemoteResult<Vec<arke_remote::mtp::Device>> {
        arke_remote::mtp::NoDevices.devices()
    }
    fn list(&self, device: &str, path: &str) -> arke_remote::RemoteResult<Vec<arke_remote::mtp::Object>> {
        arke_remote::mtp::NoDevices.list(device, path)
    }
    fn stat(&self, device: &str, path: &str) -> arke_remote::RemoteResult<arke_remote::mtp::Object> {
        arke_remote::mtp::NoDevices.stat(device, path)
    }
    fn read(
        &self,
        device: &str,
        path: &str,
        out: &mut dyn std::io::Write,
        max: u64,
        sink: &dyn arke_remote::TransferSink,
    ) -> arke_remote::RemoteResult<u64> {
        arke_remote::mtp::NoDevices.read(device, path, out, max, sink)
    }
}

/// The Linux [`Shell`] implementation.
#[derive(Default)]
pub(crate) struct LinuxShell;

/// Network location probe on Linux (standard TCP reachability; UNC shares are Windows-only).
pub(crate) struct LinuxNetProbe;

impl arke_core::net::NetProbe for LinuxNetProbe {
    fn unc(&self, _path: &Path) -> Option<PathBuf> {
        None
    }

    fn reach(&self, server: &str) -> arke_core::net::Reach {
        arke_core::net::tcp_reach(
            server,
            std::time::Duration::from_secs(2),
            std::time::Duration::from_millis(800),
        )
    }
}

fn profile_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| t!("place.profile").into_owned())
}

impl Shell for LinuxShell {
    fn file_details(&self, path: &Path) -> crate::shell::FileDetails {
        arke_platform::linux::open::file_details(path)
    }

    fn default_app(&self, path: &Path) -> Option<String> {
        arke_platform::linux::open::default_app(path)
    }

    fn volume_info(&self, root: &Path) -> Option<crate::shell::VolumeInfo> {
        arke_platform::linux::drives::volume_info(root)
    }

    fn show_properties(
        &self,
        _paths: &[PathBuf],
        _owner: Option<WindowRef>,
    ) -> Result<(), ShellError> {
        Err(ShellError::Unsupported)
    }

    fn load_places(&self) -> Vec<Place> {
        let mut places = Vec::new();
        let dirs = arke_platform::linux::desktop::user_dirs();
        if let Some(home) = dirs.home {
            places.push(Place {
                label: profile_label(&home),
                path: home,
                kind: PlaceKind::Folder(KnownFolder::Profile),
            });
        }
        let known: [(Option<PathBuf>, &str, KnownFolder); 6] = [
            (dirs.desktop, "place.desktop", KnownFolder::Desktop),
            (dirs.downloads, "place.downloads", KnownFolder::Downloads),
            (dirs.documents, "place.documents", KnownFolder::Documents),
            (dirs.pictures, "place.pictures", KnownFolder::Pictures),
            (dirs.music, "place.music", KnownFolder::Music),
            (dirs.videos, "place.videos", KnownFolder::Videos),
        ];
        for (path, key, kind) in known {
            if let Some(path) = path {
                places.push(Place {
                    label: t!(key).into_owned(),
                    path,
                    kind: PlaceKind::Folder(kind),
                });
            }
        }
        for drive in arke_platform::linux::drives::mounted_drives() {
            let space = (!drive.remote && !drive.optical)
                .then(|| arke_platform::linux::drives::disk_space(&drive.mount_point))
                .flatten();
            places.push(Place {
                label: drive.label,
                path: drive.mount_point,
                kind: PlaceKind::Drive {
                    remote: drive.remote,
                    space,
                },
            });
        }
        places
    }

    fn disk_spaces(&self, roots: &[PathBuf]) -> Vec<(PathBuf, (u64, u64))> {
        roots
            .iter()
            .filter_map(|root| {
                arke_platform::linux::drives::disk_space(root).map(|s| (root.clone(), s))
            })
            .collect()
    }

    fn open(&self, path: &Path, _sort: Option<arke_core::SortSpec>) -> Result<(), ShellError> {
        arke_platform::linux::open::open_path(path).map_err(ShellError::from)
    }

    fn expand_env(&self, input: &str) -> String {
        arke_platform::linux::desktop::expand_env(input)
    }

    fn format_time(&self, time: SystemTime) -> String {
        arke_platform::linux::desktop::format_time(time)
    }

    fn format_time_short(&self, time: SystemTime) -> String {
        let Some(then) = arke_platform::linux::desktop::local_parts(time) else {
            return String::new();
        };
        let Some(now) = arke_platform::linux::desktop::local_parts(SystemTime::now()) else {
            return arke_platform::linux::desktop::format_time(time);
        };
        let clock = format!("{:02}:{:02}", then[3], then[4]);
        let (m, d) = (then[1].to_string(), then[2].to_string());
        let then_day =
            arke_core::time::days_from_civil(i64::from(then[0]), i64::from(then[1]), i64::from(then[2]));
        let now_day =
            arke_core::time::days_from_civil(i64::from(now[0]), i64::from(now[1]), i64::from(now[2]));
        match now_day - then_day {
            0 => t!("time.today", time = clock).into_owned(),
            1 => t!("time.yesterday", time = clock).into_owned(),
            _ if then[0] == now[0] => t!("time.this_year", month = m, day = d).into_owned(),
            _ => t!("time.date", year = then[0], month = m, day = d).into_owned(),
        }
    }

    fn file_op(&self, op: &FileOp, owner: Option<WindowRef>) -> Result<OpOutcome, ShellError> {
        self.file_op_undoable(op, owner).0
    }

    fn file_op_undoable(
        &self,
        op: &FileOp,
        owner: Option<WindowRef>,
    ) -> (Result<OpOutcome, ShellError>, Option<Undo>) {
        self.file_op_tracked(op, owner, &Arc::new(OpProgress::default()))
    }

    fn file_op_tracked(
        &self,
        op: &FileOp,
        _owner: Option<WindowRef>,
        progress: &Arc<OpProgress>,
    ) -> (Result<OpOutcome, ShellError>, Option<Undo>) {
        arke_platform::linux::fileops::count_bytes(op, progress);
        let settled = SettledOp::unchecked(op.clone());
        let (res, undo) = arke_platform::linux::fileops::perform_settled(&settled, progress);
        (res.map_err(ShellError::from), undo)
    }

    fn file_op_settled(
        &self,
        op: &SettledOp,
        _owner: Option<WindowRef>,
        progress: &Arc<OpProgress>,
    ) -> (Result<OpOutcome, ShellError>, Option<Undo>) {
        arke_platform::linux::fileops::count_bytes(&op.op, progress);
        let (res, undo) = arke_platform::linux::fileops::perform_settled(op, progress);
        (res.map_err(ShellError::from), undo)
    }

    fn undo(&self, undo: &Undo, owner: Option<WindowRef>) -> Result<OpOutcome, ShellError> {
        self.undo_tracked(undo, owner, &Arc::new(OpProgress::default()))
    }

    fn undo_tracked(
        &self,
        undo: &Undo,
        _owner: Option<WindowRef>,
        progress: &Arc<OpProgress>,
    ) -> Result<OpOutcome, ShellError> {
        arke_platform::linux::fileops::undo_tracked(undo, progress).map_err(ShellError::from)
    }

    fn recycle_bin(
        &self,
        found: &mut dyn FnMut(Vec<RecycledItem>) -> bool,
    ) -> Result<(), ShellError> {
        arke_platform::linux::trash::list_each(found).map_err(ShellError::from)
    }

    fn recycle_restore(
        &self,
        items: &[RecycledItem],
        owner: Option<WindowRef>,
    ) -> Result<OpOutcome, ShellError> {
        let back = items
            .iter()
            .map(|item| PutBack {
                now: item.now.clone(),
                parent: item.from.clone(),
                name: item.name.clone(),
            })
            .collect();
        self.undo(&Undo::PutBack(back), owner)
    }

    fn recycle_purge(
        &self,
        items: &[RecycledItem],
        progress: &OpProgress,
    ) -> Result<OpOutcome, ShellError> {
        arke_platform::linux::trash::purge_items(items, progress).map_err(ShellError::from)
    }

    fn set_clipboard_files(&self, files: &ClipboardFiles) -> Result<u32, ShellError> {
        arke_platform::linux::clipboard::set_clipboard_files(files).map_err(ShellError::from)
    }

    fn clipboard_files(&self) -> Result<Option<(ClipboardFiles, u32)>, ShellError> {
        arke_platform::linux::clipboard::clipboard_files().map_err(ShellError::from)
    }

    fn clear_clipboard_if(&self, seq: u32) {
        arke_platform::linux::clipboard::clear_clipboard_if(seq);
    }

    fn clipboard_seq(&self) -> u32 {
        arke_platform::linux::clipboard::clipboard_seq()
    }

    fn clipboard_has_files(&self) -> bool {
        arke_platform::linux::clipboard::clipboard_has_files()
    }

    fn set_clipboard_text(&self, text: &str) -> Result<(), ShellError> {
        arke_platform::linux::clipboard::set_clipboard_text(text).map_err(ShellError::from)
    }

    fn is_local_disk(&self, path: &Path) -> bool {
        arke_platform::linux::drives::is_local_disk(path)
    }

    fn is_fixed_disk(&self, path: &Path) -> bool {
        arke_platform::linux::drives::is_fixed_disk(path)
    }

    fn has_recycle_bin(&self, path: &Path) -> bool {
        arke_platform::linux::drives::is_local_disk(path)
    }

    fn file_icon(&self, _path: &Path, _size: u32) -> Option<arke_core::thumbs::Thumbnail> {
        None
    }

    fn video_thumbnail(
        &self,
        path: &Path,
        max_side: u32,
    ) -> Result<Option<arke_core::thumbs::Thumbnail>, ShellError> {
        arke_platform::linux::media::video_thumbnail(path, max_side).map_err(ShellError::from)
    }

    fn media_details(
        &self,
        path: &Path,
    ) -> Result<Option<arke_core::media_info::MediaDetails>, ShellError> {
        arke_platform::linux::media::media_details(path).map_err(ShellError::from)
    }

    fn shell_menu(
        &self,
        _paths: &[PathBuf],
        _background: bool,
        _extended: bool,
    ) -> Result<ShellMenu, ShellError> {
        Ok(ShellMenu::default())
    }

    fn shell_menu_prefetch(&self) -> bool {
        false
    }

    fn invoke_shell_menu(
        &self,
        _session: u64,
        _id: u32,
        _client_point: (i32, i32),
        _owner: Option<WindowRef>,
    ) -> Result<(), ShellError> {
        Ok(())
    }

    fn release_shell_menu(&self, _session: u64) {}

    fn reveal_in_explorer(&self, path: &Path, select: bool) -> Result<(), ShellError> {
        arke_platform::linux::open::reveal_in_file_manager(path, select).map_err(ShellError::from)
    }

    fn shortcut_target(&self, path: &Path) -> Option<(PathBuf, bool)> {
        arke_platform::linux::open::shortcut_target(path)
    }

    fn create_shortcuts(
        &self,
        sources: &[PathBuf],
        dest: &Path,
    ) -> Result<Vec<PathBuf>, ShellError> {
        arke_platform::linux::open::create_shortcuts(sources, dest).map_err(ShellError::from)
    }

    fn drive_key(&self, path: &Path) -> String {
        arke_platform::linux::drives::drive_key(path)
    }

    fn is_ejectable(&self, root: &Path) -> bool {
        arke_platform::linux::drives::is_ejectable(root)
    }

    fn is_optical(&self, root: &Path) -> bool {
        arke_platform::linux::drives::is_optical(root)
    }

    fn eject_drive(&self, root: &Path) -> Result<(), ShellError> {
        arke_platform::linux::drives::eject_drive(root).map_err(ShellError::from)
    }

    fn choose_app(&self, path: &Path, _owner: Option<WindowRef>) -> Result<(), ShellError> {
        arke_platform::linux::open::choose_app(path).map_err(ShellError::from)
    }

    fn open_terminal(&self, dir: &Path) -> Result<(), ShellError> {
        arke_platform::linux::open::open_terminal(dir).map_err(ShellError::from)
    }

    fn run_in(&self, command_line: &str, dir: &Path) -> Result<(), ShellError> {
        arke_platform::linux::open::run_in(command_line, dir).map_err(ShellError::from)
    }

    fn run_program(&self, program: &Path, args: &std::ffi::OsStr) -> Result<(), ShellError> {
        arke_platform::linux::open::run_program(program, args).map_err(ShellError::from)
    }

    fn run_with_files(&self, program: &Path, files: &[PathBuf]) -> Result<(), ShellError> {
        arke_platform::linux::open::run_with_files(program, files).map_err(ShellError::from)
    }

    fn local_parts(&self, time: SystemTime) -> Option<[u16; 6]> {
        arke_platform::linux::desktop::local_parts(time)
    }

    fn decode_ansi(&self, bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn solid_state(&self, path: &Path) -> bool {
        arke_platform::linux::drives::solid_state(path)
    }

    fn net_probe(&self) -> Option<Arc<dyn arke_core::net::NetProbe>> {
        Some(Arc::new(LinuxNetProbe))
    }

    fn set_autostart(&self, on: bool) -> Result<(), ShellError> {
        let path = arke_platform::linux::desktop::autostart_desktop_path()
            .ok_or(ShellError::MissingEnv("XDG_CONFIG_HOME"))?;
        arke_platform::linux::desktop::set_desktop_entry(&path, on, true).map_err(ShellError::Io)
    }

    fn set_start_menu(&self, on: bool) -> Result<(), ShellError> {
        let path = arke_platform::linux::desktop::app_desktop_path()
            .ok_or(ShellError::MissingEnv("XDG_DATA_HOME"))?;
        arke_platform::linux::desktop::set_desktop_entry(&path, on, false).map_err(ShellError::Io)
    }

    fn pick_file(
        &self,
        request: &crate::shell::PickRequest,
        _owner: Option<WindowRef>,
    ) -> Result<Option<PathBuf>, ShellError> {
        arke_platform::linux::picker::pick_file(request).map_err(ShellError::from)
    }

    fn render_pdf(
        &self,
        path: &Path,
        page: u32,
        max: (u32, u32),
    ) -> Result<crate::shell::PdfRender, ShellError> {
        arke_platform::linux::media::render_pdf(path, page, max).map_err(ShellError::from)
    }
}

// ─── Virtual drop / elevation / Windows-only platform::sys stubs ─────────────

/// Virtual drop stub (Linux drops come through standard URI lists).
pub(crate) struct VirtualDrop;

impl VirtualDrop {
    pub(crate) fn subject(&self) -> Option<(String, usize)> {
        None
    }

    pub(crate) fn extract(
        self,
        _stage: &Path,
        _progress: &OpProgress,
    ) -> VirtualExtraction {
        VirtualExtraction {
            top: Vec::new(),
            cancelled: false,
            failed: None,
        }
    }
}

pub(crate) struct VirtualExtraction {
    pub(crate) top: Vec<PathBuf>,
    pub(crate) cancelled: bool,
    pub(crate) failed: Option<arke_platform::error::PlatformError>,
}

/// Optional Windows search service journal (not present on Linux).
#[derive(Default)]
pub(crate) struct SearchServiceJournal;

impl SearchServiceJournal {
    pub(crate) const fn new() -> Self {
        Self
    }
}

impl arke_core::journal::Journal for SearchServiceJournal {
    fn cursor(&self, _root: &Path) -> Option<arke_core::journal::Cursor> {
        None
    }

    fn follow(
        &self,
        _root: &Path,
        _from: arke_core::journal::Cursor,
        _on_event: arke_core::journal::JournalCallback,
    ) -> std::io::Result<Box<dyn Send>> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

pub(crate) const fn search_service_installed() -> bool {
    false
}

pub(crate) const fn search_service_version() -> Option<String> {
    None
}

pub(crate) const fn search_service_profiles() -> Option<arke_core::dirsize::Profiles> {
    None
}

pub(crate) const fn current_user_sid() -> Option<String> {
    None
}

pub(crate) fn refresh_ui_settings() {
    crate::motion::set_system_setting(animations_enabled());
}

pub(crate) fn sync_ui_settings(cx: &mut gpui::App) {
    refresh_ui_settings();
    cx.set_reduce_motion(!crate::motion::enabled());
}

pub(crate) const fn set_dark_frame(_window: WindowRef, _dark: bool) {}

pub(crate) const fn windows_front_to_back() -> Vec<isize> {
    Vec::new()
}

pub(crate) const fn bring_to_front(_window: WindowRef, _also: Option<u32>) {}

pub(crate) const fn move_window(
    _window: WindowRef,
    _monitor: u64,
    _screen: gpui::Bounds<gpui::Pixels>,
    _bounds: gpui::Bounds<gpui::Pixels>,
) {
}

pub(crate) const fn restore_window(_window: WindowRef) {}

pub(crate) fn serve_window_requests(
    _handler: impl Fn(isize, &[u8]) -> Option<Vec<u8>> + 'static,
) {
}

pub(crate) const fn label_app_window(_window: WindowRef) {}

pub(crate) const fn take_taskbar_identity() {}

pub(crate) fn clock() -> arke_core::index_query::Clock {
    let now = SystemTime::now();
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    arke_core::index_query::Clock {
        now: secs,
        utc_offset: arke_platform::linux::desktop::utc_offset_secs(now),
    }
}

pub(crate) fn open_in_explorer(target: &str) -> bool {
    arke_platform::linux::open::open_path(Path::new(target)).is_ok()
}

pub(crate) fn run_elevated(_exe: &Path, _args: &str) -> Result<u32, std::io::Error> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

pub(crate) const fn drive_seeks(_root: &Path) -> bool {
    false
}

pub(crate) const fn dos_device(_letter: char) -> Option<String> {
    None
}

pub(crate) const fn set_fast_copy(_enabled: bool) {}

pub(crate) const fn set_fast_recycle(_enabled: bool) {}

pub(crate) const fn is_virtual_drop(_paths: &[PathBuf]) -> bool {
    false
}

pub(crate) const fn is_shell_drop(_paths: &[PathBuf]) -> bool {
    false
}

pub(crate) const fn drop_for_shell(
    _dest: &Path,
    _modifiers: gpui::Modifiers,
) -> Option<Result<(), ShellError>> {
    None
}

pub(crate) fn drop_marshaled_on_folder(
    _marshaled: Vec<u8>,
    _folder: PathBuf,
    _keys: u32,
    _allowed: u32,
) -> Result<(), arke_platform::error::PlatformError> {
    Err(arke_platform::error::PlatformError::Unsupported)
}

pub(crate) fn eject_with_shell_verb(
    root: PathBuf,
) -> Result<(), arke_platform::error::PlatformError> {
    arke_platform::linux::drives::eject_drive(&root)
        .map_err(|_| arke_platform::error::PlatformError::Unsupported)
}

pub(crate) const fn take_virtual_drop() -> Option<Result<VirtualDrop, ShellError>> {
    None
}

pub(crate) const fn clipboard_thread() {}

pub(crate) const fn drop_thread() {}

pub(crate) const fn drop_allows(_effect: crate::platform::DropEffect) -> bool {
    true
}

pub(crate) const fn show_drop_effect(_effect: Option<crate::platform::DropEffect>) {}

pub(crate) const fn dropped_with_right_button() -> bool {
    false
}

pub(crate) fn run_on_file_op_thread<R>(f: impl FnOnce() -> R) -> Result<R, std::io::Error> {
    Ok(f())
}

pub(crate) const fn webdav_transport() -> Option<Arc<dyn arke_remote::dav::Transport>> {
    None
}

pub(crate) const fn cloud_files_available() -> bool {
    false
}

pub(crate) const fn before_quit() {}

pub(crate) const fn warm_up_recycle_bin() {}

pub(crate) const fn run_helper(_args: &[String]) -> Option<std::process::ExitCode> {
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ElevationPlan {
    Normal,
}

pub(crate) const fn elevation_plan() -> ElevationPlan {
    ElevationPlan::Normal
}

pub(crate) const fn start_unelevated(_plan: ElevationPlan) -> bool {
    false
}

pub(crate) const RELAUNCHED_ARG: &str = "--arke-relaunched";

pub(crate) const fn remembered_redirection_policy(stored: bool) -> bool {
    stored
}

pub(crate) fn restart_unguarded(_policy: impl FnOnce() -> bool) -> bool {
    false
}

pub(crate) fn make_video_thumbnail(
    path: &Path,
    max_side: u32,
) -> Option<arke_core::thumbs::Thumbnail> {
    arke_platform::linux::media::video_thumbnail(path, max_side)
        .ok()
        .flatten()
}

pub(crate) fn render_pdf_page(
    path: &Path,
    page: u32,
    max: (u32, u32),
) -> Result<crate::shell::PdfRender, arke_platform::error::PlatformError> {
    arke_platform::linux::media::render_pdf(path, page, max)
}

pub(crate) fn read_media_details(path: &Path) -> Option<arke_core::media_info::MediaDetails> {
    arke_platform::linux::media::media_details(path)
        .ok()
        .flatten()
}

#[derive(Clone, Debug)]
pub(crate) struct VideoOpenRequest<'a> {
    pub(crate) path: &'a Path,
    pub(crate) adapter_luid: u64,
    pub(crate) arke_pid: u32,
    pub(crate) max_width: u32,
    pub(crate) max_height: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct VideoOpened {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) duration: Option<f64>,
    pub(crate) has_audio: bool,
    pub(crate) handles: Vec<u64>,
    pub(crate) adapter_luid: u64,
}

#[derive(Clone, Debug)]
pub(crate) enum VideoEvent {
    Playing,
    Paused,
    Ended,
    Error(String),
    Resized {
        width: u32,
        height: u32,
        handles: Vec<u64>,
    },
}

pub(crate) struct VideoPlayer;

impl VideoPlayer {
    pub(crate) fn open(_req: &VideoOpenRequest<'_>) -> Result<(Self, VideoOpened), String> {
        Err("in-window video playback is not available on Linux".to_owned())
    }
    pub(crate) const fn play(&self) {}
    pub(crate) const fn pause(&self) {}
    pub(crate) const fn seek(&self, _seconds: f64) {}
    pub(crate) const fn set_volume(&self, _level: f64) {}
    pub(crate) const fn set_muted(&self, _muted: bool) {}
    pub(crate) const fn playing(&self) -> bool {
        false
    }
    pub(crate) const fn position(&self) -> f64 {
        0.0
    }
    pub(crate) fn events(&mut self) -> Vec<VideoEvent> {
        Vec::new()
    }
    pub(crate) const fn tick(&mut self) -> Option<(usize, f64)> {
        None
    }
}

pub(crate) const fn close_shared_handle(_handle: u64) {}

pub(crate) const fn precise_video_timer() {}

pub(crate) fn os_str_to_wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.to_string_lossy().encode_utf16().collect()
}

pub(crate) fn os_string_from_wide(units: &[u16]) -> std::ffi::OsString {
    std::ffi::OsString::from(String::from_utf16_lossy(units))
}

pub(crate) fn raw_command_line() -> String {
    std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn watch_drives() -> flume::Receiver<crate::platform::DriveEvent> {
    let (tx, rx) = flume::unbounded();
    arke_platform::linux::drives::start_watch(tx);
    rx
}

pub(crate) const fn update_jump_list(
    _pinned: &[PathBuf],
    _recent: &[PathBuf],
) -> Result<(), std::io::Error> {
    Ok(())
}

pub(crate) const fn registered_default_icon(_ext: &str) -> Option<String> {
    None
}

pub(crate) const fn registered_type_name(_ext: &str) -> Option<String> {
    None
}

// ─── Takeover stubs (Windows Explorer takeover is Windows-only) ──────────────

pub(crate) mod takeover {
    use std::path::PathBuf;

    use crate::platform::takeover::OpenRequest;

    pub(crate) struct Watcher;

    impl Watcher {
        pub(crate) fn start(_tx: flume::Sender<OpenRequest>) -> Option<Self> {
            None
        }
    }

    pub(crate) struct KeyHook;

    impl KeyHook {
        pub(crate) fn start(_tx: flume::Sender<()>) -> Option<Self> {
            None
        }
    }

    pub(crate) const fn key_skips_handler() -> bool {
        false
    }

    pub(crate) const fn forward_until_idle() {}

    pub(crate) const fn is_server_start_arg(_arg: &str) -> bool {
        false
    }

    pub(crate) fn serve() -> flume::Receiver<bool> {
        let (_, rx) = flume::bounded(1);
        rx
    }

    pub(crate) struct Linger;

    impl Linger {
        pub(crate) const fn wait(self) {}
    }

    pub(crate) fn catch_show_in_folder(
        _folder: PathBuf,
        _deliver: impl FnOnce(PathBuf, Vec<PathBuf>) + Send + 'static,
    ) -> Option<Linger> {
        None
    }

    pub(crate) const fn describe_registration() -> Vec<String> {
        Vec::new()
    }

    pub(crate) const fn follow_registration(
        _store: &gpui::Entity<crate::settings::SettingsStore>,
        _resident: bool,
        _cx: &mut gpui::App,
    ) {
    }

    pub(crate) const fn restore_cli() -> bool {
        false
    }

    pub(crate) const fn registration_allowed() -> bool {
        false
    }
}

// ─── Tray & Context Menu stubs ───────────────────────────────────────────────

pub(crate) mod tray {
    pub(crate) const fn install() -> Option<flume::Receiver<crate::platform::tray::TrayCommand>> {
        None
    }
    pub(crate) const fn set_visible(_visible: bool) -> bool {
        false
    }
    pub(crate) const fn set_takeover(_on: bool) {}
    pub(crate) fn set_update(_version: Option<String>) {}
    pub(crate) const fn remove() {}
}

pub(crate) mod context_menu {
    use std::path::{Path, PathBuf};

    use crate::shell::{MenuHandler, ShellError, ShellMenu, ShellMenuEntry, WindowRef};

    pub(crate) fn query(
        _paths: &[PathBuf],
        _background: bool,
        _extended: bool,
    ) -> Result<ShellMenu, ShellError> {
        Ok(ShellMenu::default())
    }

    pub(crate) const fn invoke(
        _session: u64,
        _id: u32,
        _client_point: (i32, i32),
        _owner: Option<WindowRef>,
    ) -> Result<(), ShellError> {
        Ok(())
    }

    pub(crate) const fn release(_session: u64) {}

    pub(crate) const fn fill_submenu(
        _session: u64,
        _index: u32,
    ) -> Result<Vec<ShellMenuEntry>, ShellError> {
        Err(ShellError::Unsupported)
    }

    pub(crate) const fn flush_clipboard() {}

    pub(crate) const fn warm_send_to(_path: &Path) {}

    pub(crate) const fn handlers(_paths: &[PathBuf], _background: bool) -> Vec<MenuHandler> {
        Vec::new()
    }

    pub(crate) const fn query_handler(
        _paths: &[PathBuf],
        _background: bool,
        _extended: bool,
        _handler: &MenuHandler,
        _group: u64,
    ) -> Result<ShellMenu, ShellError> {
        Err(ShellError::Unsupported)
    }

    pub(crate) const fn drop_handlers(_folder: &Path) -> Vec<MenuHandler> {
        Vec::new()
    }

    pub(crate) const fn query_drop_handler(
        _paths: &[PathBuf],
        _folder: &Path,
        _handler: &MenuHandler,
        _group: u64,
    ) -> Result<ShellMenu, ShellError> {
        Err(ShellError::Unsupported)
    }
}
