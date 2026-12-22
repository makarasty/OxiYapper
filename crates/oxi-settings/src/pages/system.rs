//! System page: `[system]` (autostart, update check and install), `[history]` and `debug.log_text`,
//! and the updater's state from the daemon (`Push::Update`, "Check now"). The theme
//! picker on the same page belongs to the shell. `ui.language` is the app language, not the
//! dictation one. The daemon registers autostart with the OS when the config changes.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::{fs, thread};

use oxi_core::config::{Accent, AppLanguage, Config, Rgb};
use oxi_core::history;
use oxi_core::ipc::{Push, Request};
use oxi_core::overlay::{
    AccentTheme, PRESETS, close_to_error, derive, hex, parse_seed, preset_index, seed,
};
use oxi_core::update::{self, Status};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, Weak};

use crate::constants::FOLDER_POLL;
use crate::generated::SystemState;
use crate::ipc::{Event, Link};
use crate::{AccentColors, AppWindow, Ctx, Error, report, set_accent};

/// The languages of the app's own text: config value and the name in that language. A new
/// language is one row here plus the translation of the `@tr` strings.
const APP_LANGUAGES: [(AppLanguage, &str); 1] = [(AppLanguage::En, "English")];
/// The size limit's field counts in these.
const GIB: u64 = 1 << 30;
const FOLDER_MISSING: &str =
    "This folder is gone. Nothing is saved until it is back or you choose another one.";
const FOLDER_READ_ONLY: &str =
    "This folder cannot be written to. Nothing is saved: choose another one.";
const FOLDER_IS_A_FILE: &str = "This is a file, not a folder. Nothing is saved: choose a folder.";
const FOLDER_REFUSED: &str = "The \"OxiYapper history\" folder here holds other files. Nothing is saved: choose another one.";

const HEX_REFUSED: &str = "Use six hex digits, like #D93A3F";
const CLOSE_TO_ERROR: &str = "Close to the error colour. Errors keep their icon and text.";

/// The window's colours for one theme of a derived accent.
fn colors(t: &AccentTheme) -> AccentColors {
    let v = |c: Rgb| u32::from_be_bytes([0, c.0, c.1, c.2]);
    AccentColors {
        accent: v(t.accent),
        hover: v(t.hover),
        pressed: v(t.pressed),
        on_accent: v(t.on_accent),
        text: v(t.text),
        tint: v(t.tint),
        heat: t.heat.map(v),
    }
}

/// Shows `seed` everywhere in the window: both themes recolour at once and the picker follows.
fn show_accent(window: &AppWindow, seed: Rgb) {
    set_accent(
        window,
        colors(&derive(seed, true)),
        colors(&derive(seed, false)),
    );
    let s = window.global::<SystemState>();
    s.set_accent_selected(
        preset_index(seed)
            .and_then(|i| i32::try_from(i).ok())
            .unwrap_or(-1),
    );
    s.set_accent_hex(hex(seed).into());
    s.set_accent_saved(hex(seed).into());
    s.set_accent_error(SharedString::new());
    s.set_accent_notice(
        if close_to_error(seed) {
            CLOSE_TO_ERROR
        } else {
            ""
        }
        .into(),
    );
}

/// The presets as the picker draws them: in both themes, the derived `accent` and the ink of the
/// check on it.
fn bind_swatches(s: &SystemState<'_>) {
    let c = |v: Rgb| slint::Color::from_rgb_u8(v.0, v.1, v.2);
    let column = |dark: bool, pick: fn(&AccentTheme) -> Rgb| {
        ModelRc::from(PRESETS.map(|p| c(pick(&derive(p.seed, dark)))))
    };
    s.set_swatch_names(ModelRc::from(PRESETS.map(|p| SharedString::from(p.name))));
    s.set_swatch_fill_dark(column(true, |t| t.accent));
    s.set_swatch_ink_dark(column(true, |t| t.on_accent));
    s.set_swatch_fill_light(column(false, |t| t.accent));
    s.set_swatch_ink_light(column(false, |t| t.on_accent));
}

/// Saves a picked or typed seed and shows it at once (the live preview is the app itself).
fn apply_accent(weak: &Weak<AppWindow>, ctx: &Ctx, seed: Rgb) {
    apply(weak, ctx, |cfg| cfg.ui.accent = Accent::Hex(seed));
    if let Some(window) = weak.upgrade() {
        show_accent(&window, seed);
    }
}

pub fn bind(window: &AppWindow, ctx: &Ctx) {
    let s = window.global::<SystemState>();
    let file = ctx.config.borrow();
    bind_swatches(&s);
    show_accent(window, seed(file.config.ui.accent));
    s.set_autostart(file.config.system.autostart);
    s.set_update_check(file.config.system.update_check);
    s.set_auto_update(file.config.system.auto_update);
    s.set_log_text(file.config.debug.log_text);
    s.set_app_languages(ModelRc::from(
        APP_LANGUAGES.map(|(_, name)| SharedString::from(name)),
    ));
    s.set_app_language(language_row(file.config.ui.language));
    s.set_history_on(file.config.history.enabled);
    #[allow(
        clippy::cast_precision_loss,
        reason = "whole numbers far below 2^24 in any sane config"
    )]
    {
        s.set_history_days(file.config.history.max_days as f32);
        // Up, so a limit under 1 GB is not shown as "No limit"; the note says what it really is.
        s.set_history_gb(file.config.history.max_bytes.div_ceil(GIB) as f32);
    }
    s.set_history_limit_note(limit_note(file.config.history.max_bytes).into());
    s.set_can_browse(cfg!(windows));
    drop(file);

    let (w, c) = (window.as_weak(), ctx.clone());
    s.on_autostart_toggled(move |on| apply(&w, &c, |cfg| cfg.system.autostart = on));
    let (w, c) = (window.as_weak(), ctx.clone());
    s.on_update_check_toggled(move |on| apply(&w, &c, |cfg| cfg.system.update_check = on));
    let (w, c) = (window.as_weak(), ctx.clone());
    s.on_auto_update_toggled(move |on| apply(&w, &c, |cfg| cfg.system.auto_update = on));
    bind_update(window, ctx);
    let (w, c) = (window.as_weak(), ctx.clone());
    s.on_log_text_toggled(move |on| apply(&w, &c, |cfg| cfg.debug.log_text = on));
    let (w, c) = (window.as_weak(), ctx.clone());
    s.on_app_language_picked(move |row| {
        if let Some((language, _)) = usize::try_from(row).ok().and_then(|r| APP_LANGUAGES.get(r)) {
            apply(&w, &c, |cfg| cfg.ui.language = *language);
        }
    });
    let (w, c) = (window.as_weak(), ctx.clone());
    s.on_accent_picked(move |row| {
        if let Some(preset) = usize::try_from(row).ok().and_then(|r| PRESETS.get(r)) {
            apply_accent(&w, &c, preset.seed);
        }
    });
    let (w, c) = (window.as_weak(), ctx.clone());
    s.on_accent_typed(move |text| match parse_seed(&text) {
        Some(rgb) => apply_accent(&w, &c, rgb),
        // Nothing is saved: the field keeps what was typed and says why.
        None => {
            if let Some(window) = w.upgrade() {
                window
                    .global::<SystemState>()
                    .set_accent_error(HEX_REFUSED.into());
            }
        }
    });
    let (w, dir) = (window.as_weak(), ctx.layout.config_dir.clone());
    s.on_open_settings_folder(move || open_folder(&w, &dir));
    let (w, dir) = (window.as_weak(), ctx.layout.logs_dir.clone());
    s.on_open_logs_folder(move || open_folder(&w, &dir));

    let (w, c) = (window.as_weak(), ctx.clone());
    s.on_history_toggled(move |on| apply(&w, &c, |cfg| cfg.history.enabled = on));
    let (w, c) = (window.as_weak(), ctx.clone());
    s.on_history_days_changed(move |days| apply(&w, &c, |cfg| cfg.history.max_days = whole(days)));
    let (w, c) = (window.as_weak(), ctx.clone());
    s.on_history_gb_changed(move |gb| {
        apply(&w, &c, |cfg| {
            cfg.history.max_bytes = u64::from(whole(gb)) * GIB;
        });
        if let Some(window) = w.upgrade() {
            window
                .global::<SystemState>()
                .set_history_limit_note(SharedString::new());
        }
    });

    let check = Rc::new(Timer::default());
    let (w, c, t) = (window.as_weak(), ctx.clone(), check.clone());
    s.on_history_check(move || show_folder(&w, &c, &t));
    let (w, c, t) = (window.as_weak(), ctx.clone(), check.clone());
    s.on_history_browse(move |path| browse(&w, &c, &t, &path));
    let (w, c) = (window.as_weak(), ctx.clone());
    s.on_history_folder_typed(move |text| typed(&w, &c, &check, &text));
}

/// The updater's line and buttons follow the daemon's `Update` pushes; it sends the state to a
/// window that connects. With no daemon the line shows this build's version.
fn bind_update(window: &AppWindow, ctx: &Ctx) {
    let s = window.global::<SystemState>();
    show_update(&s, &Status::Unknown);
    s.set_update_live(ctx.ipc.link() == Link::Online);
    let w = window.as_weak();
    let events = ctx.ipc.subscribe(move |event| {
        let Some(window) = w.upgrade() else {
            return;
        };
        let s = window.global::<SystemState>();
        match event {
            Event::Link(link) => {
                s.set_update_live(*link == Link::Online);
                if *link != Link::Online {
                    show_update(&s, &Status::Unknown);
                }
            }
            Event::Push(Push::Update { status }) => show_update(&s, status),
            Event::Push(_) => {}
        }
    });
    let ipc = ctx.ipc.clone();
    s.on_check_update(move || {
        // Held by this callback: a rebind replaces it and so stops the old one.
        let _ = &events;
        ipc.send(Request::CheckUpdate);
    });
}

fn show_update(s: &SystemState<'_>, status: &Status) {
    s.set_update_status(update::status_line(status, oxi_core::VERSION).into());
    let page = match status {
        Status::Available { page, .. } => page.as_str(),
        _ => "",
    };
    s.set_update_page(page.into());
}

/// The "!" of a size limit the GB field can only show rounded up: the daemon trims to the stored
/// bytes, so the person must see them. Empty for whole GB (and 0, no limit).
fn limit_note(bytes: u64) -> String {
    if bytes.is_multiple_of(GIB) {
        return String::new();
    }
    #[expect(clippy::cast_precision_loss, reason = "one decimal digit is shown")]
    let size = match bytes {
        b if b < 1 << 20 => format!("{b} bytes"),
        b if b < GIB => format!("{:.1} MB", b as f64 / f64::from(1 << 20)),
        b => format!("{:.2} GB", b as f64 / GIB as f64),
    };
    format!(
        "The settings file limits recordings to {size}; the field shows it rounded up. Older recordings are removed past {size}."
    )
}

/// A value of a `0..999` field as the whole number it stands for.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a field holds a whole number, 0..999 or a larger stored limit"
)]
fn whole(value: f32) -> u32 {
    value.round().max(0.0) as u32
}

/// Where the folder dialog opens: `path`, the field's text, or the nearest folder of it that
/// exists (DS-13.4); with none (an empty field) the nearest existing folder of the recordings
/// folder in use. The dialog never gets a missing path: it would open in its own default.
#[cfg(windows)]
fn browse_start(path: &str, default: &Path) -> PathBuf {
    Path::new(path.trim())
        .ancestors()
        .chain(default.ancestors())
        .find(|d| !d.as_os_str().is_empty() && d.is_dir())
        .unwrap_or(default)
        .to_path_buf()
}

/// Opens the dialog at [`browse_start`]; picking the folder it opened on changes nothing.
#[cfg(windows)]
fn browse(weak: &Weak<AppWindow>, ctx: &Ctx, check: &Rc<Timer>, path: &str) {
    let default = history::folder(
        &ctx.config.borrow().config.history,
        &ctx.layout.history_dir(),
    );
    let start = browse_start(path, &default);
    if let Some(path) = rfd::FileDialog::new().set_directory(start).pick_folder() {
        choose(weak, ctx, check, picked_folder(&path));
    }
}

/// Enter in the folder field. Its unchanged text writes nothing, so the default folder is not
/// pinned by a look at it; empty is the default folder again; a relative path is refused.
fn typed(weak: &Weak<AppWindow>, ctx: &Ctx, check: &Rc<Timer>, text: &str) {
    let text = text.trim().trim_matches('"');
    let now = history::folder(
        &ctx.config.borrow().config.history,
        &ctx.layout.history_dir(),
    );
    if Path::new(text) == now {
        return;
    }
    let folder = if text.is_empty() {
        Ok(String::new())
    } else if Path::new(text).is_absolute() {
        // Known limit: the stat runs on the UI thread, so a share that is offline can stall it; move it
        // to the check's thread when that shows up.
        if fs::metadata(text).is_ok_and(|m| !m.is_dir()) {
            Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, FOLDER_IS_A_FILE).into())
        } else {
            picked_folder(Path::new(text))
        }
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Type the whole path of a folder, from its drive.",
        )
        .into())
    };
    choose(weak, ctx, check, folder);
}

/// Saves a chosen folder and shows it; a refused one is reported and the field shows the saved one.
fn choose(weak: &Weak<AppWindow>, ctx: &Ctx, check: &Rc<Timer>, folder: Result<String, Error>) {
    match folder {
        Ok(folder) => apply(weak, ctx, |cfg| cfg.history.folder = folder),
        Err(e) => report(weak, Err(e)),
    }
    show_folder(weak, ctx, check);
}

/// The config value for a picked folder. The app's own [`history::OWNED_DIR`] (what Open shows)
/// stands for the folder around it: the daemon appends that name itself. A name that is not valid
/// text would be stored as U+FFFD and point elsewhere, so it is refused.
fn picked_folder(path: &Path) -> Result<String, Error> {
    let own = path
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case(history::OWNED_DIR));
    let chosen = if own {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    chosen.to_str().map(str::to_owned).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "That folder's name is not valid text. Choose another one.",
        )
        .into()
    })
}

/// No native dialog on this OS: `can-browse` hides the button.
#[cfg(not(windows))]
fn browse(_: &Weak<AppWindow>, _: &Ctx, _: &Rc<Timer>, _: &str) {}

/// Fills the folder row. The check touches the disk and a UNC path to an offline host can block,
/// so it runs off the UI thread; a newer check replaces the timer and drops the older answer.
/// Known limit: a folder that vanishes while the page stays open shows on the next visit; upgrade
/// when the daemon reports its save failures to this window.
fn show_folder(weak: &Weak<AppWindow>, ctx: &Ctx, check: &Rc<Timer>) {
    let Some(window) = weak.upgrade() else {
        return;
    };
    let s = window.global::<SystemState>();
    let cfg = ctx.config.borrow().config.history.clone();
    let chosen = PathBuf::from(cfg.folder.trim());
    let path = history::folder(&cfg, &ctx.layout.history_dir());
    s.set_history_path(path.to_string_lossy().as_ref().into());
    if !chosen.is_absolute() {
        check.stop();
        s.set_history_folder(SharedString::new());
        s.set_history_problem(SharedString::new());
        return;
    }
    s.set_history_folder(chosen.to_string_lossy().as_ref().into());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        // The page is gone when the window closed first.
        let _ = tx.send(folder_problem(&chosen));
    });
    let (w, stop) = (weak.clone(), Rc::downgrade(check));
    check.start(TimerMode::Repeated, FOLDER_POLL, move || {
        let problem = match rx.try_recv() {
            Err(TryRecvError::Empty) => return,
            answer => answer.unwrap_or_default(),
        };
        if let Some(check) = stop.upgrade() {
            check.stop();
        }
        if let Some(window) = w.upgrade() {
            window
                .global::<SystemState>()
                .set_history_problem(problem.into());
        }
    });
}

/// Why the daemon would not save into `chosen`, empty when it would. A missing folder is fine
/// while the path to it can be reached (the daemon's `claim` creates it); it is gone only with its
/// drive or share. Then the folder, or what holds it, must take a file, and its
/// [`history::OWNED_DIR`] must be absent, empty or marked as the app's.
fn folder_problem(chosen: &Path) -> &'static str {
    if !chosen.is_dir() {
        if chosen.exists() {
            return FOLDER_IS_A_FILE;
        }
        return match chosen.parent() {
            Some(parent) if parent.is_dir() => writable(parent),
            _ => FOLDER_MISSING,
        };
    }
    let own = chosen.join(history::OWNED_DIR);
    if fs::symlink_metadata(own.join(history::MARKER)).is_ok_and(|m| m.is_file()) {
        return writable(&own);
    }
    match fs::read_dir(&own) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => writable(chosen),
        Ok(mut files) => {
            if files.next().is_none() {
                writable(&own)
            } else {
                FOLDER_REFUSED
            }
        }
        Err(_) => FOLDER_REFUSED,
    }
}

/// Empty when a file can be made in `dir` (and is removed again), else [`FOLDER_READ_ONLY`].
/// The name is unique per call: two checks at once must not delete each other's file.
fn writable(dir: &Path) -> &'static str {
    static CALLS: AtomicU32 = AtomicU32::new(0);
    let n = CALLS.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".oxiyapper-write-test-{}-{n}", std::process::id()));
    if fs::write(&probe, b"").is_err() {
        return FOLDER_READ_ONLY;
    }
    let _ = fs::remove_file(probe);
    ""
}

/// The picker row of `language`.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "a handful of rows"
)]
fn language_row(language: AppLanguage) -> i32 {
    APP_LANGUAGES
        .iter()
        .position(|(l, _)| *l == language)
        .unwrap_or(0) as i32
}

fn open_folder(weak: &Weak<AppWindow>, dir: &Path) {
    report(weak, oxi_platform::open::open(dir).map_err(Error::from));
}

fn apply(weak: &Weak<AppWindow>, ctx: &Ctx, change: impl FnOnce(&mut Config)) {
    change(&mut ctx.config.borrow_mut().config);
    report(weak, ctx.save());
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    /// Two folder checks at once (the page used to start two per visit) shared one probe name and
    /// one deleted the other's file: a `PermissionDenied` shown as "read-only".
    #[test]
    fn folder_checks_at_once_never_see_a_read_only_folder() {
        let root = crate::testing::scratch_dir(&format!("oxi-probe-{}", std::process::id()));
        let racers: Vec<_> = (0..4)
            .map(|_| {
                let root = root.clone();
                thread::spawn(move || (0..300).all(|_| writable(&root).is_empty()))
            })
            .collect();
        for racer in racers {
            assert!(racer.join().unwrap(), "a probe collided with another");
        }
        assert_eq!(
            fs::read_dir(&root).unwrap().count(),
            0,
            "probes are removed"
        );
    }

    #[test]
    fn the_owned_folder_stands_for_its_parent_and_bad_names_are_refused() {
        let root = crate::testing::scratch_dir(&format!("oxi-picked-{}", std::process::id()));
        let own = root.join(history::OWNED_DIR);
        fs::create_dir_all(&own).unwrap();
        assert_eq!(picked_folder(&own).unwrap(), root.to_str().unwrap());
        assert_eq!(picked_folder(&root).unwrap(), root.to_str().unwrap());
        let lone = OsString::from_wide(&[u16::from(b'a'), 0xD800]);
        assert!(picked_folder(&root.join(lone)).is_err());
    }

    #[test]
    fn the_folder_dialog_opens_on_the_field_or_the_default_folder() {
        let root = crate::testing::scratch_dir(&format!("oxi-start-{}", std::process::id()));
        let default = root.join("default");
        assert_eq!(
            browse_start("", &default),
            root,
            "default missing: its nearest folder"
        );
        assert_eq!(browse_start("  ", &default), root);
        fs::create_dir_all(&default).unwrap();
        assert_eq!(browse_start("", &default), default, "an empty field");
        fs::remove_dir(&default).unwrap();
        assert_eq!(browse_start(root.to_str().unwrap(), &default), root);
        let gone = root.join("gone").join("deeper");
        assert_eq!(browse_start(gone.to_str().unwrap(), &default), root);
    }
}

#[cfg(test)]
mod accent_tests {
    use super::*;

    /// The window's built-in Red equals what the derivation gives for the default seed, so a fresh
    /// config and a picked Red look the same.
    #[test]
    fn the_default_seed_derives_the_built_in_red() {
        let red = seed(Accent::Default);
        assert_eq!(colors(&derive(red, true)), AccentColors::RED_DARK);
        assert_eq!(colors(&derive(red, false)), AccentColors::RED_LIGHT);
        assert_eq!(preset_index(red), Some(0));
    }
}

#[cfg(test)]
mod update_tests {
    use super::*;
    use crate::Page;
    use crate::ipc::Cmd;

    #[test]
    fn the_updater_line_follows_the_daemon_and_check_now_asks_it() {
        let (window, ipc, sent, _) = crate::testing::linked("system", "update", Page::System);
        let s = window.global::<SystemState>();
        assert!(s.get_update_live(), "the fake link is up");
        assert_eq!(
            s.get_update_status(),
            format!("Version {}", oxi_core::VERSION)
        );

        s.invoke_check_update();
        assert_eq!(
            sent.try_iter().last(),
            Some(Cmd::Send(Request::CheckUpdate))
        );

        let page = "https://github.com/makarasty/OxiYapper/releases/tag/v9.0.0";
        ipc.deliver(&Event::Push(Push::Update {
            status: Status::Available {
                version: "9.0.0".into(),
                page: page.into(),
            },
        }));
        assert_eq!(s.get_update_status(), "Update available · 9.0.0");
        assert_eq!(s.get_update_page(), page);

        ipc.deliver(&Event::Push(Push::Update {
            status: Status::UpToDate,
        }));
        assert_eq!(s.get_update_page(), "");

        ipc.deliver(&Event::Link(Link::Offline));
        assert!(!s.get_update_live());
        assert_eq!(
            s.get_update_status(),
            format!("Version {}", oxi_core::VERSION)
        );
    }
}
