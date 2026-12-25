// no console window behind the tray app on Windows release builds
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(all(feature = "mas", any(feature = "launch-agent", feature = "private-api")))]
compile_error!("the mas feature needs --no-default-features, which drops launch-agent and private-api");

mod diagnostics;
#[cfg(target_os = "macos")]
mod key_tap;
mod login_item;
mod private_fs;
#[cfg(target_os = "macos")]
mod rest;
mod schedule;

use diagnostics::Phase;
use schedule::{hms, Schedule, Showing};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command as ProcCommand;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder, Wry};

const CREDITS_URL: &str = "https://github.com/brettferdosi/remindful";

// one reminder: what it says, how often, and how it looks. before there could
// be several, these fields sat at the top of config.json; any a file lacks
// take the defaults the single reminder had
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
struct Nudge {
    id: u32,
    enabled: bool,
    message: String,
    symbol: String,
    interval_secs: u32,
    play_sound: bool,
    auto_dismiss_secs: u32,
    break_ideas: bool,
    style: String,
    text_size: String,
    // no longer shown anywhere; still saved because 0.2.0 needs it to read the file
    show_counts: bool,
    sound: String,
    snooze_mins: u32,
    layout: String,
    // how the reminder fades in and out (ANIMATIONS)
    animation: String,
}

impl Default for Nudge {
    fn default() -> Self {
        Self {
            id: 1,
            enabled: true,
            message: "Time to step away".into(),
            symbol: "figure".into(),
            interval_secs: 30 * 60,
            play_sound: true,
            auto_dismiss_secs: 0,
            break_ideas: true,
            style: "frosted".into(),
            text_size: "standard".into(),
            show_counts: true,
            sound: "chime".into(),
            snooze_mins: 5,
            layout: "classic".into(),
            animation: "calm".into(),
        }
    }
}

// any field a file lacks takes its default, so a partial file still loads
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
struct Config {
    enabled_on_wake: bool,
    reset_on_wake: bool,
    launch_at_login: bool,
    count_total: u32,
    #[serde(default = "default_menu_bar_timer")]
    menu_bar_timer: String,
    #[serde(default)]
    nudges: Vec<Nudge>,
}

const STYLES: &[&str] = &["frosted", "dusk", "ocean", "forest", "midnight"];
const TEXT_SIZES: &[&str] = &["standard", "large", "xlarge"];
const SOUNDS: &[&str] = &["chime", "glass", "hero", "ping", "purr", "submarine"];
const MENU_BAR_TIMERS: &[&str] = &["never", "last5", "always"];
const LAYOUTS: &[&str] = &["classic", "card", "ring"];
const ANIMATIONS: &[&str] = &["calm", "bloom", "whisper"];
const SYMBOLS: &[&str] = &["figure", "drop", "eye", "breath", "pill", "bell"];
const MAX_NUDGES: usize = 8;
// the shortest and longest gap between reminders that Settings offers
const MIN_INTERVAL_SECS: u32 = 5 * 60;
const MAX_INTERVAL_SECS: u32 = 8 * 60 * 60;

// a nudge due this soon comes along with a reminder that is opening, rather
// than following it a minute later
const JOIN_WINDOW: Duration = Duration::from_secs(60);

// when the "last5" menu bar timer appears
const LAST_MINUTES: Duration = Duration::from_secs(5 * 60);

fn default_menu_bar_timer() -> String {
    "never".into()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled_on_wake: true,
            reset_on_wake: true,
            launch_at_login: false,
            count_total: 0,
            menu_bar_timer: default_menu_bar_timer(),
            nudges: vec![Nudge::default()],
        }
    }
}

// what the Settings pages show: the global options, then each nudge with the
// seconds until it fires (0 while on screen, -1 with no timer)
#[derive(Serialize, Clone)]
struct PublicState {
    enabled_on_wake: bool,
    reset_on_wake: bool,
    launch_at_login: bool,
    menu_bar_timer: String,
    enabled: bool,
    showing: bool,
    nudges: Vec<NudgeState>,
    // a change that didn't stick, for Settings to say so
    problem: Option<String>,
}

#[derive(Serialize, Clone)]
struct NudgeState {
    #[serde(flatten)]
    nudge: Nudge,
    remaining_secs: i64,
}

// what a reminder window shows: the look of the nudge it opened for, and a
// line for each other nudge it answers
#[derive(Serialize, Clone)]
struct OverlayState {
    #[serde(flatten)]
    look: Nudge,
    also: Vec<AlsoNow>,
    // picks the break idea, so each reminder gets the next one
    count_total: u32,
}

#[derive(Serialize, Clone)]
struct AlsoNow {
    message: String,
    symbol: String,
}

struct App {
    config: Mutex<Config>,
    // take after config, and never hold across a window, menu or tray call:
    // those run on the main thread, where the overlay focus handler takes it
    schedule: Mutex<Schedule>,
    menu: Mutex<Option<Menu<Wry>>>,
    countdown_items: Mutex<Vec<MenuItem<Wry>>>,
    toggle_item: Mutex<Option<MenuItem<Wry>>>,
    tray: Mutex<Option<TrayIcon<Wry>>>,
    pause_menu: Mutex<Option<Submenu<Wry>>>,
    last_label: Mutex<String>,
    problems: Mutex<Problems>,
    // the last nudge deleted, for Undo
    deleted: Mutex<Option<Deleted>>,
    // each reminder window's fade: a counter that stops an earlier fade when a
    // newer one starts (0 = never faded), and the opacity it last set
    fades: Mutex<HashMap<String, (u64, f64)>>,
}

struct Deleted {
    nudge: Nudge,
    index: usize,
    // the nudge turned on because it was left alone, which Undo turns back off
    forced_on: Option<u32>,
}

// what last failed; each clears when the same kind of change next succeeds
#[derive(Default)]
struct Problems {
    // A failed recovery rename protects the original for this entire run.
    recovery_failed: bool,
    save: bool,
    login_item: Option<String>,
    // the unreadable settings file that was moved aside at launch
    set_aside: Option<String>,
}

impl Problems {
    fn text(&self) -> Option<String> {
        if self.recovery_failed {
            Some("Nudge couldn’t read or move your settings file. Reminder changes last only until you quit. Repair or move config.json, then reopen Nudge.".into())
        } else if self.save {
            Some("Settings couldn’t be saved, so changes will be lost when Nudge quits.".into())
        } else if let Some(name) = &self.set_aside {
            Some(format!(
                "Your settings file couldn’t be read, so Nudge started with the defaults. The old file is kept as {name}."
            ))
        } else if let Some(text) = &self.login_item {
            Some(text.clone())
        } else {
            None
        }
    }
}

// keys typed in the moment a reminder opens were meant for another app;
// letting them dismiss it would close the reminder before anyone sees it
#[cfg(target_os = "macos")]
const DISMISS_GRACE: Duration = Duration::from_millis(1500);

// the folder Nudge keeps its files in. a debug build can be pointed elsewhere
// with NUDGE_TEST_DATA_DIR, so a test copy never touches real settings
fn test_data_dir() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    {
        std::env::var_os("NUDGE_TEST_DATA_DIR").filter(|dir| !dir.is_empty()).map(PathBuf::from)
    }
    #[cfg(not(debug_assertions))]
    {
        None
    }
}

fn data_dir() -> Option<PathBuf> {
    test_data_dir().or_else(|| dirs::config_dir().map(|dir| dir.join("nudge")))
}

// None only without a home folder; a failed create_dir_all shows up when the save fails
fn config_path() -> Option<PathBuf> {
    let dir = data_dir()?;
    let _ = private_fs::create_dir_all(&dir);
    Some(dir.join("config.json"))
}

// config.json from any version: before there could be several nudges, the one
// reminder's settings sat at the top level, and they become the first nudge
fn parse_config(text: &str) -> Option<Config> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let mut config: Config = serde_json::from_value(value.clone()).ok()?;
    if config.nudges.is_empty() {
        let mut first: Nudge = serde_json::from_value(value).ok()?;
        first.id = 1;
        config.nudges.push(first);
    }
    // settings and delete pick a nudge by id, so a repeated id (or a missing
    // one, which reads as 1) in a hand-edited file would change or delete
    // several at once; later repeats get fresh ids
    let mut seen = std::collections::HashSet::new();
    for index in 0..config.nudges.len() {
        if !seen.insert(config.nudges[index].id) {
            let id = new_id(&config.nudges);
            config.nudges[index].id = id;
            seen.insert(id);
        }
    }
    // a lone nudge has no switch of its own; the master switch covers it
    if let [only] = config.nudges.as_mut_slice() {
        only.enabled = true;
    }
    sanitize(&mut config);
    Some(config)
}

// hold a loaded file to the same limits Settings enforces; a hand-edited
// interval of 0, say, would reopen the reminder on every tick
fn sanitize(config: &mut Config) {
    config.nudges.truncate(MAX_NUDGES);
    keep_if_known(&mut config.menu_bar_timer, MENU_BAR_TIMERS, default_menu_bar_timer());
    let defaults = Nudge::default();
    for nudge in &mut config.nudges {
        nudge.interval_secs = nudge.interval_secs.clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS);
        nudge.auto_dismiss_secs = nudge.auto_dismiss_secs.min(600);
        nudge.snooze_mins = nudge.snooze_mins.min(30);
        keep_if_known(&mut nudge.style, STYLES, defaults.style.clone());
        keep_if_known(&mut nudge.layout, LAYOUTS, defaults.layout.clone());
        keep_if_known(&mut nudge.symbol, SYMBOLS, defaults.symbol.clone());
        keep_if_known(&mut nudge.text_size, TEXT_SIZES, defaults.text_size.clone());
        keep_if_known(&mut nudge.sound, SOUNDS, defaults.sound.clone());
        keep_if_known(&mut nudge.animation, ANIMATIONS, defaults.animation.clone());
    }
}

fn keep_if_known(value: &mut String, known: &[&str], fallback: String) {
    if !known.contains(&value.as_str()) {
        *value = fallback;
    }
}

// one above the highest id, or the lowest free id when that would pass
// u32::MAX (only a hand-edited file gets that high)
fn new_id(nudges: &[Nudge]) -> u32 {
    let taken = |id: u32| nudges.iter().any(|n| n.id == id);
    let highest = nudges.iter().map(|n| n.id).max().unwrap_or(0);
    highest
        .checked_add(1)
        .unwrap_or_else(|| (1..=u32::MAX).find(|&id| !taken(id)).unwrap_or(0))
}

// the first nudge is also written at the top level, where older builds look,
// so going back to one keeps the main reminder (it drops the rest if it saves)
fn config_json(config: &Config) -> serde_json::Value {
    let mut value = serde_json::to_value(config).unwrap_or_default();
    let first = config.nudges.first().and_then(|n| serde_json::to_value(n).ok());
    if let (Some(serde_json::Value::Object(fields)), Some(top)) = (first, value.as_object_mut()) {
        for (key, field) in fields {
            if key != "id" {
                top.insert(key, field);
            }
        }
    }
    value
}

fn load_config() -> std::io::Result<(Config, Option<PathBuf>)> {
    config_path().map(|path| load_from(&path)).transpose().map(Option::unwrap_or_default)
}

// a file that exists but can't be read (a bad hand edit, one in another text
// encoding, or one written by a newer version) is moved aside rather than left
// for the next save to replace; returns where it went
fn load_from(path: &std::path::Path) -> std::io::Result<(Config, Option<PathBuf>)> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((Config::default(), None)),
        Err(_) => Vec::new(),
    };
    if let Some(config) = String::from_utf8(bytes).ok().and_then(|text| parse_config(&text)) {
        return Ok((config, None));
    }
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut kept = path.with_file_name(format!("config.json.bad-{stamp}"));
    let mut n = 1;
    while kept.exists() {
        n += 1;
        kept = path.with_file_name(format!("config.json.bad-{stamp}-{n}"));
    }
    fs::rename(path, &kept)?;
    println!("settings could not be read; kept them as {}", kept.display());
    Ok((Config::default(), Some(kept)))
}

fn save_config(app: &AppHandle) {
    let _step = diagnostics::span(Phase::ConfigSave);
    let state = app.state::<App>();
    let recovery_failed = state.problems.lock().unwrap().recovery_failed;
    let json = config_json(&state.config.lock().unwrap());
    let result = match (serde_json::to_string_pretty(&json), config_path()) {
        (Ok(text), Some(path)) => replace_file(&path, &text, recovery_failed),
        (Err(error), _) => Err(std::io::Error::other(error)),
        (_, None) => Err(std::io::Error::other("no config folder")),
    };
    if let Err(error) = &result {
        println!("saving settings failed: {error:?}");
    }
    state.problems.lock().unwrap().save = result.is_err();
}

// write beside the file, flush it to disk, then rename over it, so a write that
// fails part way (a full disk, say) or a power loss just after the rename leaves
// the old settings whole rather than a cut-off or empty file
fn replace_file(path: &std::path::Path, text: &str, recovery_failed: bool) -> std::io::Result<()> {
    if recovery_failed {
        return Ok(());
    }
    let temp = path.with_extension("json.tmp");
    let result = (|| {
        use std::io::Write;
        let mut file = private_fs::create(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn nudges(app: &AppHandle) -> Vec<Nudge> {
    app.state::<App>().config.lock().unwrap().nudges.clone()
}

// each enabled nudge with its interval, for starting timers
fn enabled_timers(nudges: &[Nudge]) -> Vec<(u32, Duration)> {
    nudges
        .iter()
        .filter(|n| n.enabled)
        .map(|n| (n.id, Duration::from_secs(n.interval_secs as u64)))
        .collect()
}

fn snapshot(app: &AppHandle) -> PublicState {
    let state = app.state::<App>();
    let problem = state.problems.lock().unwrap().text();
    let config = state.config.lock().unwrap().clone();
    let schedule = state.schedule.lock().unwrap();
    let now = Instant::now();
    PublicState {
        nudges: config
            .nudges
            .into_iter()
            .map(|nudge| NudgeState {
                remaining_secs: schedule.remaining(nudge.id, now),
                nudge,
            })
            .collect(),
        enabled_on_wake: config.enabled_on_wake,
        reset_on_wake: config.reset_on_wake,
        launch_at_login: config.launch_at_login,
        menu_bar_timer: config.menu_bar_timer,
        enabled: schedule.on,
        showing: schedule.showing.is_some(),
        problem,
    }
}

fn overlay_state(app: &AppHandle) -> OverlayState {
    let state = app.state::<App>();
    let config = state.config.lock().unwrap().clone();
    let (look, due) = state
        .schedule
        .lock()
        .unwrap()
        .showing
        .as_ref()
        .map(|s| (s.look, s.due.clone()))
        .unwrap_or_default();
    let find = |id: u32| config.nudges.iter().find(|n| n.id == id);
    let also = due
        .iter()
        .filter(|&&id| id != look)
        .filter_map(|&id| find(id))
        .map(|n| AlsoNow {
            message: n.message.clone(),
            symbol: n.symbol.clone(),
        })
        .collect();
    OverlayState {
        // a nudge deleted while its reminder is up falls back to the first
        look: find(look).or(config.nudges.first()).cloned().unwrap_or_default(),
        also,
        count_total: config.count_total,
    }
}

fn broadcast(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    rest::end();
    let _ = app.emit("nudge://state", snapshot(app));
}

fn is_on(app: &AppHandle) -> bool {
    app.state::<App>().schedule.lock().unwrap().on
}

// the master switch: on starts every enabled nudge's timer over, off stops
// them all and takes down any reminder
fn set_reminders(app: &AppHandle, on: bool) {
    if !on {
        close_windows(app);
    }
    let timers = enabled_timers(&nudges(app));
    {
        let state = app.state::<App>();
        let mut schedule = state.schedule.lock().unwrap();
        schedule.on = on;
        schedule.restart(&timers, Instant::now());
    }
    refresh_tray(app);
    broadcast(app);
}

fn toggle_reminders(app: &AppHandle) {
    set_reminders(app, !is_on(app));
}

// short countdown shown beside the tray icon, per the "menu bar timer"
// setting: to the soonest nudge, and hidden while a reminder is showing
fn menu_bar_title(mode: &str, schedule: &Schedule, now: Instant) -> Option<String> {
    if schedule.showing.is_some() {
        return None;
    }
    let secs = schedule.soonest()?.saturating_duration_since(now).as_secs();
    let show = match mode {
        "always" => true,
        "last5" => secs <= LAST_MINUTES.as_secs(),
        _ => false,
    };
    show.then(|| hms(secs))
}

// how long before a nudge is due the clock has to tick, for the menu bar
// countdown; the spare time is there because macOS may end a rest late
#[cfg(any(target_os = "macos", test))]
fn tick_lead(mode: &str) -> Duration {
    const SPARE: Duration = Duration::from_secs(15);
    match mode {
        "always" => Duration::MAX,
        "last5" => LAST_MINUTES + SPARE,
        _ => SPARE,
    }
}

fn refresh_tray(app: &AppHandle) {
    let _step = diagnostics::span(Phase::TrayRefresh);
    let state = app.state::<App>();
    let (mode, messages) = {
        let _wait = diagnostics::span(Phase::TrayConfig);
        let config = state.config.lock().unwrap();
        let messages: Vec<(u32, String)> =
            config.nudges.iter().map(|n| (n.id, n.message.clone())).collect();
        (config.menu_bar_timer.clone(), messages)
    };
    let names: Vec<(u32, &str)> = messages.iter().map(|(id, m)| (*id, m.as_str())).collect();
    let now = Instant::now();
    let (enabled, lines, title) = {
        let _wait = diagnostics::span(Phase::TraySchedule);
        let schedule = state.schedule.lock().unwrap();
        let title = menu_bar_title(&mode, &schedule, now);
        (schedule.on, schedule.menu_lines(&names, now), title)
    };
    // the title and on/off state are part of the cache key so mode changes and
    // the end of a preview (same label, reminders now off) apply immediately
    let text = format!("{}|{}|{}", enabled, lines.join("\n"), title.clone().unwrap_or_default());

    {
        let mut last = state.last_label.lock().unwrap();
        if *last == text {
            return;
        }
        *last = text.clone();
    }

    // clone the handles and drop the guards first: each setter below blocks
    // until the main thread runs it, and the main thread may be waiting on
    // these same locks inside another refresh_tray call
    let menu = state.menu.lock().unwrap().clone();
    let items = state.countdown_items.lock().unwrap().clone();
    let toggle = state.toggle_item.lock().unwrap().clone();
    let pause = state.pause_menu.lock().unwrap().clone();
    let tray = state.tray.lock().unwrap().clone();

    let menu_step = diagnostics::span(Phase::TrayMenu);
    let items = match menu {
        Some(menu) => sync_countdown_items(app, &menu, items, lines.len()),
        None => items,
    };
    for (item, line) in items.iter().zip(&lines) {
        let _ = item.set_text(line);
    }
    *state.countdown_items.lock().unwrap() = items;
    if let Some(item) = toggle {
        let _ = item.set_text(if enabled {
            "Turn Reminders Off"
        } else {
            "Turn Reminders On"
        });
    }
    if let Some(menu) = pause {
        // pausing only makes sense while reminders are on
        let _ = menu.set_enabled(enabled);
    }
    drop(menu_step);
    let _icon_step = diagnostics::span(Phase::TrayIcon);
    if let Some(tray) = tray {
        let _ = tray.set_tooltip(lines.first());
        // an empty title, not None: on macOS None leaves the last countdown up
        let _ = tray.set_title(Some(title.as_deref().unwrap_or("")));
        let icon = if enabled {
            tauri::include_image!("icons/tray-on.png")
        } else {
            tauri::include_image!("icons/tray-off.png")
        };
        // plain set_icon clears the template flag on macOS, which leaves the
        // bell black on a dark menu bar
        let _ = tray.set_icon_with_as_template(Some(icon), cfg!(target_os = "macos"));
    }
}

// one disabled countdown line per nudge at the top of the menu, added and
// removed as the count changes; there is always at least one
fn sync_countdown_items(
    app: &AppHandle,
    menu: &Menu<Wry>,
    mut items: Vec<MenuItem<Wry>>,
    count: usize,
) -> Vec<MenuItem<Wry>> {
    while items.len() < count {
        let id = format!("countdown-{}", items.len());
        let Ok(item) = MenuItem::with_id(app, id, "", false, None::<&str>) else {
            break;
        };
        if menu.insert(&item, items.len()).is_err() {
            break;
        }
        items.push(item);
    }
    while items.len() > count.max(1) {
        if let Some(item) = items.pop() {
            let _ = menu.remove(&item);
        }
    }
    items
}

// cover every screen with the reminder for `look`, answering the nudges in
// `due` (none for a preview); false when no window could open
fn show_overlay(app: &AppHandle, look: u32, due: Vec<u32>, counted: bool) -> bool {
    let _step = diagnostics::span(Phase::OverlayOpen);
    let state = app.state::<App>();
    let seq = {
        let mut schedule = state.schedule.lock().unwrap();
        if schedule.showing.is_some() {
            return false;
        }
        schedule.next_seq()
    };

    let monitors = match app.available_monitors() {
        Ok(monitors) if !monitors.is_empty() => monitors,
        _ => match app.primary_monitor() {
            Ok(Some(monitor)) => vec![monitor],
            _ => return false,
        },
    };

    let mut opened = Vec::new();
    for (index, monitor) in monitors.iter().enumerate() {
        let label = format!("overlay-{}-{}", seq, index);
        let position = monitor.position();
        let size = monitor.size();
        let scale = monitor.scale_factor();

        let mut builder = WebviewWindowBuilder::new(
            app,
            &label,
            WebviewUrl::App("overlay.html".into()),
        )
        .title("nudge")
        .position(position.x as f64 / scale, position.y as f64 / scale)
        .inner_size(size.width as f64 / scale, size.height as f64 / scale)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(cfg!(target_os = "macos"));
        #[cfg(any(not(target_os = "macos"), feature = "private-api"))]
        {
            builder = builder.transparent(true);
        }

        if cfg!(target_os = "macos") {
            // real behind-window blur (NSVisualEffectView); the page adds only a light tint
            use tauri::window::{Effect, EffectState, EffectsBuilder};
            builder = builder
                .theme(Some(tauri::Theme::Dark))
                .effects(
                    EffectsBuilder::new()
                        .effect(Effect::HudWindow)
                        .state(EffectState::Active)
                        .build(),
                );
        } else {
            builder = builder.fullscreen(true);
        }

        match builder.build() {
            Ok(window) => {
                #[cfg(target_os = "macos")]
                {
                    float_over_everything(&window);
                    // invisible until the page has its content and fades in
                    state.fades.lock().unwrap().insert(label.clone(), (0, 0.0));
                    set_window_alpha(app, &label, 0.0);
                }
                #[cfg(not(target_os = "macos"))]
                let _ = window;
                opened.push(label);
            }
            Err(error) => println!("overlay {label} failed to create: {error:?}"),
        }
    }

    // nothing on screen: leave the schedule as it was so callers can roll back
    if opened.is_empty() {
        return false;
    }

    // count only reminders that actually appeared
    if counted {
        let mut config = state.config.lock().unwrap();
        config.count_total = config.count_total.saturating_add(1);
        drop(config);
        save_config(app);
    }

    let primary = opened.first().cloned();
    #[cfg(target_os = "macos")]
    let opened_labels = opened.clone();
    let mut schedule = state.schedule.lock().unwrap();
    schedule.open(Showing {
        look,
        due,
        seq,
        windows: opened,
        shown_at: Instant::now(),
    });
    // any key may now dismiss it, so the key tap listens until it closes
    #[cfg(target_os = "macos")]
    key_tap::set_active(true);
    drop(schedule);

    // a page that never asks for its fade must not leave the reminder invisible
    #[cfg(target_os = "macos")]
    {
        let handle = app.clone();
        let labels = opened_labels;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            for label in labels {
                let waiting = handle.state::<App>().fades.lock().unwrap().get(&label).is_some_and(|fade| fade.0 == 0);
                if waiting {
                    fade_window(&handle, &label, 1.0, 0);
                }
            }
        });
    }

    #[cfg(target_os = "macos")]
    let _ = app.show();
    // take keyboard focus so "press any key" works and keystrokes stop going
    // to the app underneath; the build-time focus flag is ignored while the
    // app is inactive
    if let Some(window) = primary.and_then(|label| app.get_webview_window(&label)) {
        let _ = window.set_focus();
    }
    // the sound and break length are the look nudge's
    let (sound, break_secs) = {
        let config = state.config.lock().unwrap();
        let nudge = config.nudges.iter().find(|n| n.id == look).or(config.nudges.first());
        (
            nudge.and_then(|n| n.play_sound.then(|| n.sound.clone())),
            nudge.map_or(0, |n| n.auto_dismiss_secs),
        )
    };
    if let Some(sound) = sound {
        play_sound(&sound);
    }

    // auto-dismiss after a configured delay so the reminder can never be missed
    // forever, e.g. when the global key listener lacks permission
    if break_secs > 0 {
        let wait = Duration::from_secs(break_secs as u64);
        let handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(wait);
            let dismiss_handle = handle.clone();
            let _ = handle.run_on_main_thread(move || {
                // ignore timers left over from an earlier reminder that was
                // dismissed by hand before this one opened
                let same_reminder = dismiss_handle
                    .state::<App>()
                    .schedule
                    .lock()
                    .unwrap()
                    .showing
                    .as_ref()
                    .is_some_and(|s| s.seq == seq);
                if same_reminder {
                    finish_overlay(&dismiss_handle, None);
                }
            });
        });
    }

    refresh_tray(app);
    broadcast(app);
    true
}

// how long a reminder takes to fade out on macOS
#[cfg(target_os = "macos")]
const LEAVE_MS: u64 = 220;

// take the reminder off every screen; the caller decides what its nudges do next
fn close_windows(app: &AppHandle) -> Option<Showing> {
    let state = app.state::<App>();
    let mut schedule = state.schedule.lock().unwrap();
    let shown = schedule.close()?;
    // nothing is left to dismiss, so key presses are no longer wanted
    #[cfg(target_os = "macos")]
    key_tap::set_active(false);
    drop(schedule);
    // on macOS the windows fade out on every screen first; one that never
    // became visible closes at once
    #[cfg(target_os = "macos")]
    {
        let visible = {
            let state = app.state::<App>();
            let fades = state.fades.lock().unwrap();
            shown.windows.iter().any(|label| fades.get(label).is_some_and(|fade| fade.1 > 0.01))
        };
        if visible {
            for label in &shown.windows {
                fade_window(app, label, 0.0, LEAVE_MS);
            }
            let handle = app.clone();
            let labels = shown.windows.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(LEAVE_MS + 30));
                let closer = handle.clone();
                let _ = handle.run_on_main_thread(move || remove_windows(&closer, &labels));
            });
            return Some(shown);
        }
    }
    remove_windows(app, &shown.windows);
    Some(shown)
}

fn remove_windows(app: &AppHandle, labels: &[String]) {
    let _step = diagnostics::span(Phase::OverlayClose);
    for label in labels {
        if let Some(window) = app.get_webview_window(label) {
            let _ = window.close();
        }
        #[cfg(target_os = "macos")]
        app.state::<App>().fades.lock().unwrap().remove(label);
    }
    // only hide the whole app when no settings window is open that the user
    // may still be interacting with, and no newer reminder has opened
    #[cfg(target_os = "macos")]
    {
        let showing = app.state::<App>().schedule.lock().unwrap().showing.is_some();
        if !showing && app.get_webview_window("settings").is_none() {
            let _ = app.hide();
        }
    }
}

// dismiss the reminder and carry on: the nudges it answered start over, a
// full interval from now or, when snoozed, a few minutes
fn finish_overlay(app: &AppHandle, snooze_mins: Option<u32>) {
    let Some(shown) = close_windows(app) else {
        return;
    };
    let snooze = snooze_mins.map(|minutes| Duration::from_secs(minutes.clamp(1, 240) as u64 * 60));
    let timers: Vec<_> = enabled_timers(&nudges(app))
        .into_iter()
        .filter(|(id, _)| shown.due.contains(id))
        .map(|(id, interval)| (id, snooze.unwrap_or(interval)))
        .collect();
    app.state::<App>()
        .schedule
        .lock()
        .unwrap()
        .resume(&timers, Instant::now());
    refresh_tray(app);
    broadcast(app);
}

// the macOS blur is a native layer under the page, so only the window's own
// opacity can fade it together with the content. a reminder window opens at 0
// and its page asks for the fade in once it has its content; a newer fade
// takes over from where the last one got to
#[cfg(target_os = "macos")]
fn fade_window(app: &AppHandle, label: &str, to: f64, ms: u64) {
    let (generation, from) = {
        let state = app.state::<App>();
        // a fade in only for a reminder still on screen: a page that asks late
        // must not bring back one that was just dismissed. holding the schedule
        // while the counter moves means a close lands before or after, never between
        let schedule = state.schedule.lock().unwrap();
        if to > 0.0 && !schedule.showing.as_ref().is_some_and(|s| s.windows.iter().any(|w| w == label)) {
            return;
        }
        let mut fades = state.fades.lock().unwrap();
        let Some(fade) = fades.get_mut(label) else {
            return;
        };
        fade.0 += 1;
        (fade.0, fade.1)
    };
    let handle = app.clone();
    let label = label.to_string();
    std::thread::spawn(move || {
        let start = Instant::now();
        loop {
            let t = if ms == 0 {
                1.0
            } else {
                (start.elapsed().as_secs_f64() * 1000.0 / ms as f64).min(1.0)
            };
            // an S-curve starts gently, so a hitch while the page first paints stays unseen
            let alpha = from + (to - from) * t * t * (3.0 - 2.0 * t);
            match handle.state::<App>().fades.lock().unwrap().get_mut(&label) {
                Some(fade) if fade.0 == generation => fade.1 = alpha,
                _ => return,
            }
            let target = handle.clone();
            let name = label.clone();
            if handle.run_on_main_thread(move || set_window_alpha(&target, &name, alpha)).is_err() || t >= 1.0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(16));
        }
    });
}

#[cfg(target_os = "macos")]
fn set_window_alpha(app: &AppHandle, label: &str, alpha: f64) {
    use objc2_app_kit::NSWindow;
    let Some(window) = app.get_webview_window(label) else {
        return;
    };
    let Ok(pointer) = window.ns_window() else {
        return;
    };
    // SAFETY: Tauri hands back the window's live NSWindow, and this runs on the main thread
    let ns_window: &NSWindow = unsafe { &*pointer.cast() };
    ns_window.setAlphaValue(alpha);
}

// the reminder page calls this when it has its content, to fade the window in;
// the fade out is close_windows's. the other platforms have no native blur and
// fade in the page
#[tauri::command]
fn overlay_fade(window: tauri::WebviewWindow, ms: u64) {
    #[cfg(target_os = "macos")]
    if window.label().starts_with("overlay-") {
        fade_window(window.app_handle(), window.label(), 1.0, ms.min(2000));
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (window, ms);
}

#[tauri::command]
fn close_overlay(app: AppHandle) {
    let handle = app.clone();
    // a double click or key repeat can queue this twice; the second one finds
    // nothing on screen and does nothing
    let _ = app.run_on_main_thread(move || finish_overlay(&handle, None));
}

fn on_wake(app: &AppHandle, slept: Duration) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || on_wake_main(&handle, slept));
}

fn on_wake_main(app: &AppHandle, slept: Duration) {
    let state = app.state::<App>();
    let (enabled_on_wake, reset_on_wake) = {
        let config = state.config.lock().unwrap();
        (config.enabled_on_wake, config.reset_on_wake)
    };

    finish_overlay(app, None);
    let on = is_on(app);
    if enabled_on_wake && !on {
        set_reminders(app, true);
    } else if on && reset_on_wake {
        // restart the timers but keep what is left of a pause
        let timers = enabled_timers(&nudges(app));
        state.schedule.lock().unwrap().after_wake(&timers, Instant::now(), slept);
    } else if on {
        let timers = enabled_timers(&nudges(app));
        state.schedule.lock().unwrap().shorten_pause(&timers, slept, Instant::now());
    }
    refresh_tray(app);
    broadcast(app);
}

// global key listener: dismiss the reminder on any key press, even when some
// other app is frontmost (the overlay webview never gets those key events).
// needs Input Monitoring permission; without it the reminder still closes on
// a click or a key typed into it
#[cfg(target_os = "macos")]
fn global_key_listener(app: AppHandle) {
    // modifiers never arrive as key presses; Tab moves focus between the
    // reminder's buttons, and a key held with Control, Option or Command is a
    // shortcut (VoiceOver's too), so neither dismisses
    let result = key_tap::listen(move |keycode, shortcut| {
        if keycode == key_tap::TAB || shortcut {
            return;
        }
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let labels = {
                let state = handle.state::<App>();
                let schedule = state.schedule.lock().unwrap();
                match schedule.showing.as_ref() {
                    Some(shown) if shown.shown_at.elapsed() >= DISMISS_GRACE => shown.windows.clone(),
                    _ => return,
                }
            };
            // a focused overlay page gets the key itself (and keeps Enter/Space
            // for its buttons); this listener covers keys typed into other apps
            let overlay_focused = labels.iter().any(|label| {
                handle
                    .get_webview_window(label)
                    .and_then(|window| window.is_focused().ok())
                    .unwrap_or(false)
            });
            if !overlay_focused {
                finish_overlay(&handle, None);
            }
        });
    });
    if let Err(error) = result {
        println!("global key listener unavailable: {error}");
    }
}

fn tick_loop(app: AppHandle) {
    let mut last_checked = Instant::now();
    let mut last_wall = SystemTime::now();
    loop {
        std::thread::sleep(Duration::from_millis(500));
        #[cfg(target_os = "macos")]
        rest::rest(&app);

        let wall_delta = SystemTime::now()
            .duration_since(last_wall)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let steady_delta = last_checked.elapsed().as_secs();
        last_checked = Instant::now();
        last_wall = SystemTime::now();
        if wall_delta > steady_delta + 3 {
            on_wake(&app, Duration::from_secs(wall_delta - steady_delta));
        }

        // on the main thread, so a menu click (pause, turn off) can't land
        // between the due check and the reminder, and a tray refresh started
        // here can't finish after one the click triggered
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || tick(&handle));
    }
}

fn tick(app: &AppHandle) {
    let now = Instant::now();
    let (joined, due) = {
        let state = app.state::<App>();
        let mut schedule = state.schedule.lock().unwrap();
        if schedule.showing.is_some() {
            let joined = schedule.due_now(now, Duration::ZERO, false);
            schedule.join(&joined);
            (joined, Vec::new())
        } else {
            (Vec::new(), schedule.due_now(now, JOIN_WINDOW, false))
        }
    };
    if !joined.is_empty() {
        // the reminder on screen gains a line for each, without a second
        // sound or count
        let _ = app.emit("nudge://overlay", overlay_state(app));
        refresh_tray(app);
        broadcast(app);
    } else if let Some(&look) = due.first() {
        if !show_overlay(app, look, due.clone(), true) {
            // no window could open; try again after the next interval
            let timers: Vec<_> = enabled_timers(&nudges(app))
                .into_iter()
                .filter(|(id, _)| due.contains(id))
                .collect();
            app.state::<App>().schedule.lock().unwrap().resume(&timers, now);
            refresh_tray(app);
            broadcast(app);
        }
    } else {
        refresh_tray(app);
    }
}

const CHIME: &[u8] = include_bytes!("assets/chime.wav");

// the chime is written out for the system player to read. it goes in this
// user's cache folder: a fixed name in the shared temp folder could be a link
// another user planted
fn chime_path() -> Option<PathBuf> {
    let dir = dirs::cache_dir()?.join("nudge");
    fs::create_dir_all(&dir).ok()?;
    Some(dir.join("chime.wav"))
}

fn play_sound(name: &str) {
    // macOS ships the other sounds; everywhere else they fall back to the chime
    #[cfg(target_os = "macos")]
    if name != "chime" && SOUNDS.contains(&name) {
        let mut chars = name.chars();
        let file = match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => return,
        };
        let path = format!("/System/Library/Sounds/{file}.aiff");
        // opened, not stat-ed, so the privacy manifest only has to cover the app's own folder
        if fs::File::open(&path).is_ok() {
            let _ = ProcCommand::new("afplay").arg(path).spawn();
            return;
        }
    }
    let _ = name;
    let Some(path) = chime_path() else { return };
    if let Ok(mut file) = std::fs::File::create(&path) {
        use std::io::Write;
        let _ = file.write_all(CHIME);
        let path_string = path.display().to_string();
        let result = if cfg!(target_os = "macos") {
            ProcCommand::new("afplay").arg(&path_string).spawn()
        } else if cfg!(target_os = "windows") {
            quiet(ProcCommand::new("powershell"))
                .args([
                    "-NoProfile",
                    "-Command",
                    &format!(
                        "(New-Object Media.SoundPlayer '{}').PlaySync()",
                        path_string.replace('\'', "''")
                    ),
                ])
                .spawn()
        } else {
            ProcCommand::new("paplay").arg(&path_string).spawn().or_else(|_| {
                ProcCommand::new("aplay").arg(&path_string).spawn()
            })
        };
        let _ = result;
    }
}

// Take a Break Now: the next nudge due, early. with reminders off (or every
// nudge off) it shows the first nudge and starts nothing when dismissed
fn take_break_now(app: &AppHandle) {
    let state = app.state::<App>();
    let first = state.config.lock().unwrap().nudges.first().map_or(1, |n| n.id);
    let due = {
        let schedule = state.schedule.lock().unwrap();
        if schedule.showing.is_some() {
            return;
        }
        schedule.due_now(Instant::now(), JOIN_WINDOW, true)
    };
    let look = due.first().copied().unwrap_or(first);
    if show_overlay(app, look, due, true) {
        let timers = enabled_timers(&nudges(app));
        state.schedule.lock().unwrap().end_pause(&timers, Instant::now());
    }
}

// hide any reminder and hold every nudge back at least `minutes`
fn pause_reminders(app: &AppHandle, minutes: u32) {
    if !is_on(app) {
        return;
    }
    close_windows(app);
    let ids: Vec<u32> = enabled_timers(&nudges(app)).into_iter().map(|(id, _)| id).collect();
    let until = Instant::now() + Duration::from_secs(minutes.clamp(1, 240) as u64 * 60);
    app.state::<App>().schedule.lock().unwrap().pause(&ids, until);
    refresh_tray(app);
    broadcast(app);
}

#[tauri::command]
fn snooze(app: AppHandle, minutes: u32) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || finish_overlay(&handle, Some(minutes)));
}

// async: a sync command runs inside the IPC callback on the main thread, where
// building the overlay windows deadlocks on Windows
#[tauri::command]
async fn preview_reminder(app: AppHandle, id: u32) {
    let handle = app.clone();
    // a preview answers no nudge: timers keep running and dismissing it
    // restarts nothing
    let _ = app.run_on_main_thread(move || {
        show_overlay(&handle, id, Vec::new(), false);
    });
}

#[tauri::command]
fn get_overlay(app: AppHandle) -> OverlayState {
    overlay_state(&app)
}

#[tauri::command]
fn preview_sound(sound: String) {
    if SOUNDS.contains(&sound.as_str()) {
        play_sound(&sound);
    }
}

// the release build is a GUI-subsystem process on Windows; without this flag
// every helper it starts flashes a console window and can steal focus
#[allow(unused_mut)]
fn quiet(mut command: ProcCommand) -> ProcCommand {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
}

// Only fixed destinations reach the system launcher. No diagnostic text or
// other user input belongs in a browser request.
const ISSUE_URL: &str = "https://github.com/weskcode/nudge/issues/new";

#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
fn browser_result(status: std::io::Result<std::process::ExitStatus>) -> Result<(), String> {
    let status = status.map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("browser launcher exited with {status}"))
    }
}

// open and start return as soon as the browser has the address
#[cfg(any(target_os = "macos", windows))]
fn launch(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let status = ProcCommand::new("open").arg(url).status();
    #[cfg(windows)]
    let status = quiet(ProcCommand::new("cmd")).args(["/c", "start", "", url]).status();
    browser_result(status)
}

// xdg-open can wait until a browser it started quits, so only its start is
// reported, and it is reaped on its own thread
#[cfg(not(any(target_os = "macos", windows)))]
fn launch(url: &str) -> Result<(), String> {
    let mut child = ProcCommand::new("xdg-open").arg(url).spawn().map_err(|error| error.to_string())?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

async fn open_url(url: &'static str) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || launch(url)).await.map_err(|error| error.to_string())?
}

#[tauri::command]
async fn open_credits() -> Result<(), String> {
    open_url(CREDITS_URL).await
}

#[tauri::command]
async fn open_issue() -> Result<(), String> {
    open_url(ISSUE_URL).await
}

#[tauri::command]
fn get_state(app: AppHandle) -> PublicState {
    snapshot(&app)
}

// the options every nudge shares
#[tauri::command]
fn set_config(
    app: AppHandle,
    enabled_on_wake: Option<bool>,
    reset_on_wake: Option<bool>,
    launch_at_login: Option<bool>,
    menu_bar_timer: Option<String>,
) {
    let state = app.state::<App>();
    {
        let mut config = state.config.lock().unwrap();
        if let Some(value) = enabled_on_wake {
            config.enabled_on_wake = value;
        }
        if let Some(value) = reset_on_wake {
            config.reset_on_wake = value;
        }
        if let Some(value) = menu_bar_timer.filter(|v| MENU_BAR_TIMERS.contains(&v.as_str())) {
            config.menu_bar_timer = value;
        }
    }
    if let Some(enable) = launch_at_login {
        let result = login_item::set_enabled(&app, enable);
        match &result {
            Ok(()) => state.config.lock().unwrap().launch_at_login = enable,
            Err(error) => println!("launch at login change failed: {error}"),
        }
        state.problems.lock().unwrap().login_item = result.err().map(|error| login_item::problem_text(&error));
    }
    save_config(&app);
    refresh_tray(&app);
    broadcast(&app);
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn set_nudge(
    app: AppHandle,
    id: u32,
    enabled: Option<bool>,
    message: Option<String>,
    symbol: Option<String>,
    interval_secs: Option<u32>,
    play_sound: Option<bool>,
    auto_dismiss_secs: Option<u32>,
    break_ideas: Option<bool>,
    style: Option<String>,
    text_size: Option<String>,
    sound: Option<String>,
    snooze_mins: Option<u32>,
    layout: Option<String>,
    animation: Option<String>,
) {
    let state = app.state::<App>();
    // what the schedule has to hear, applied once the config lock is released
    let (start, stop) = {
        let mut config = state.config.lock().unwrap();
        let only = config.nudges.len() == 1;
        let Some(nudge) = config.nudges.iter_mut().find(|n| n.id == id) else {
            return;
        };
        let mut start = false;
        let mut stop = false;
        if let Some(secs) = interval_secs.filter(|&secs| secs > 0) {
            nudge.interval_secs = secs.clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS);
            // a new interval restarts the timer
            start = true;
        }
        // a lone nudge can't be turned off by itself; the master switch covers it
        if let Some(value) = enabled.filter(|&value| value || !only) {
            if value != nudge.enabled {
                nudge.enabled = value;
                start |= value;
                stop = !value;
            }
        }
        if let Some(value) = message {
            nudge.message = value;
        }
        if let Some(value) = symbol.filter(|v| SYMBOLS.contains(&v.as_str())) {
            nudge.symbol = value;
        }
        if let Some(value) = play_sound {
            nudge.play_sound = value;
        }
        if let Some(value) = auto_dismiss_secs {
            nudge.auto_dismiss_secs = value.min(600);
        }
        if let Some(value) = break_ideas {
            nudge.break_ideas = value;
        }
        if let Some(value) = style.filter(|v| STYLES.contains(&v.as_str())) {
            nudge.style = value;
        }
        if let Some(value) = text_size.filter(|v| TEXT_SIZES.contains(&v.as_str())) {
            nudge.text_size = value;
        }
        if let Some(value) = sound.filter(|v| SOUNDS.contains(&v.as_str())) {
            nudge.sound = value;
        }
        if let Some(value) = snooze_mins {
            nudge.snooze_mins = value.min(30);
        }
        if let Some(value) = layout.filter(|v| LAYOUTS.contains(&v.as_str())) {
            nudge.layout = value;
        }
        if let Some(value) = animation.filter(|v| ANIMATIONS.contains(&v.as_str())) {
            nudge.animation = value;
        }
        let timer = (nudge.id, Duration::from_secs(nudge.interval_secs as u64));
        ((start && nudge.enabled).then_some(timer), stop)
    };
    {
        let mut schedule = state.schedule.lock().unwrap();
        if let Some(timer) = start {
            schedule.resume(&[timer], Instant::now());
        }
        if stop {
            schedule.next.remove(&id);
        }
    }
    save_config(&app);
    refresh_tray(&app);
    broadcast(&app);
}

// a new nudge with the usual defaults, its timer running; None at the limit
#[tauri::command]
fn add_nudge(app: AppHandle) -> Option<u32> {
    let state = app.state::<App>();
    let nudge = {
        let mut config = state.config.lock().unwrap();
        if config.nudges.len() >= MAX_NUDGES {
            return None;
        }
        let id = new_id(&config.nudges);
        let nudge = Nudge {
            id,
            message: "New nudge".into(),
            symbol: "bell".into(),
            ..Nudge::default()
        };
        config.nudges.push(nudge.clone());
        nudge
    };
    save_config(&app);
    let timer = (nudge.id, Duration::from_secs(nudge.interval_secs as u64));
    state.schedule.lock().unwrap().resume(&[timer], Instant::now());
    refresh_tray(&app);
    broadcast(&app);
    Some(nudge.id)
}

// there is always at least one nudge, so the last can't be deleted
#[tauri::command]
fn delete_nudge(app: AppHandle, id: u32) {
    let state = app.state::<App>();
    let survivor = {
        let mut config = state.config.lock().unwrap();
        if config.nudges.len() <= 1 || !config.nudges.iter().any(|n| n.id == id) {
            return;
        }
        let index = config.nudges.iter().position(|n| n.id == id).unwrap_or(0);
        let nudge = config.nudges.remove(index);
        // a lone nudge has no switch of its own, so it can't be left off
        let survivor = match config.nudges.as_mut_slice() {
            [only] if !only.enabled => {
                only.enabled = true;
                Some((only.id, Duration::from_secs(only.interval_secs as u64)))
            }
            _ => None,
        };
        *state.deleted.lock().unwrap() = Some(Deleted { nudge, index, forced_on: survivor.map(|(id, _)| id) });
        survivor
    };
    save_config(&app);
    {
        let mut schedule = state.schedule.lock().unwrap();
        schedule.forget(id);
        if let Some(timer) = survivor {
            schedule.resume(&[timer], Instant::now());
        }
    }
    refresh_tray(&app);
    broadcast(&app);
}

// put a deleted nudge back where it stood, with its own id unless another
// nudge has taken it since; None at the limit
fn restore_nudge(config: &mut Config, mut nudge: Nudge, index: usize) -> Option<u32> {
    if config.nudges.len() >= MAX_NUDGES {
        return None;
    }
    let at = if config.nudges.iter().any(|n| n.id == nudge.id) {
        nudge.id = new_id(&config.nudges);
        config.nudges.len()
    } else {
        index.min(config.nudges.len())
    };
    let id = nudge.id;
    config.nudges.insert(at, nudge);
    Some(id)
}

// the config side of Undo: the nudge back in place, the nudge the delete
// switched on off again; returns the restored id, its timer if it is on, and
// the nudge switched back off
fn undo_into(config: &mut Config, deleted: Deleted) -> Option<(u32, Option<Duration>, Option<u32>)> {
    let Deleted { nudge, index, forced_on } = deleted;
    let timer = nudge.enabled.then(|| Duration::from_secs(nudge.interval_secs as u64));
    let id = restore_nudge(config, nudge, index)?;
    let forced_on = forced_on.filter(|&other| {
        config.nudges.iter_mut().find(|n| n.id == other).map(|n| n.enabled = false).is_some()
    });
    Some((id, timer, forced_on))
}

// Undo after Delete: the nudge comes back with its settings and a fresh timer,
// and a nudge the delete switched on goes back off. at the limit nothing
// changes and Undo stays available
#[tauri::command]
fn undo_delete(app: AppHandle) -> Option<u32> {
    let state = app.state::<App>();
    let (id, timer, forced_on) = {
        let mut config = state.config.lock().unwrap();
        let mut deleted = state.deleted.lock().unwrap();
        if config.nudges.len() >= MAX_NUDGES {
            return None;
        }
        undo_into(&mut config, deleted.take()?)?
    };
    save_config(&app);
    {
        let mut schedule = state.schedule.lock().unwrap();
        if let Some(after) = timer {
            schedule.resume(&[(id, after)], Instant::now());
        }
        if let Some(other) = forced_on {
            schedule.next.remove(&other);
        }
    }
    refresh_tray(&app);
    broadcast(&app);
    Some(id)
}

#[tauri::command]
fn set_enabled(app: AppHandle, enabled: bool) {
    if enabled != is_on(&app) {
        set_reminders(&app, enabled);
    }
}

const ABOUT_CREDITS: &str =
    "Inspired by remindful by Brett Gutstein\nhttps://github.com/brettferdosi/remindful";

// the standard About panel, in front: like Settings, it would otherwise open
// behind the frontmost app. name, version and icon come from the bundle
#[cfg(target_os = "macos")]
fn show_about(app: &AppHandle) {
    use objc2::runtime::AnyObject;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSAboutPanelOptionCredits, NSAboutPanelOptionVersion, NSApplication, NSColor, NSFont,
        NSFontAttributeName, NSForegroundColorAttributeName, NSMutableParagraphStyle,
        NSParagraphStyleAttributeName, NSTextAlignment,
    };
    use objc2_foundation::{NSAttributedString, NSDictionary, NSString};

    let _ = app.show();
    // menu clicks arrive on the main thread, where AppKit has to be used
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let ns_app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    ns_app.activateIgnoringOtherApps(true);

    // credits in the small secondary system style the panel uses elsewhere;
    // a bare attributed string falls back to 12pt Helvetica in black
    let font = NSFont::systemFontOfSize(NSFont::smallSystemFontSize());
    let color = NSColor::secondaryLabelColor();
    let paragraph = NSMutableParagraphStyle::new();
    paragraph.setAlignment(NSTextAlignment::Center);
    // SAFETY: AppKit's attribute and option keys are constant NSStrings, and
    // each value is the type its key expects
    unsafe {
        let attributes = NSDictionary::<NSString, AnyObject>::from_slices(
            &[NSFontAttributeName, NSForegroundColorAttributeName, NSParagraphStyleAttributeName],
            &[font.as_ref(), color.as_ref(), paragraph.as_ref()],
        );
        let credits = NSAttributedString::new_with_attributes(&NSString::from_str(ABOUT_CREDITS), &attributes);
        // an empty build version drops the repeated "(1.0.5)" after the version
        let no_build = NSString::from_str("");
        let options = NSDictionary::<NSString, AnyObject>::from_slices(
            &[NSAboutPanelOptionCredits, NSAboutPanelOptionVersion],
            &[credits.as_ref(), no_build.as_ref()],
        );
        ns_app.orderFrontStandardAboutPanelWithOptions(&options);
    }
}

// a reminder window above the menu bar and fullscreen apps, on every Space.
// without a native window the reminder still shows, just not over those
#[cfg(target_os = "macos")]
fn float_over_everything(window: &tauri::WebviewWindow) {
    use objc2_app_kit::{NSWindow, NSWindowCollectionBehavior};
    let Ok(pointer) = window.ns_window() else {
        return;
    };
    // SAFETY: Tauri hands back the window's live NSWindow, and reminders are
    // opened on the main thread
    let ns_window: &NSWindow = unsafe { &*pointer.cast() };
    const NS_MAIN_MENU_WINDOW_LEVEL: isize = 24;
    ns_window.setLevel(NS_MAIN_MENU_WINDOW_LEVEL);
    ns_window.setCollectionBehavior(
        ns_window.collectionBehavior()
            | NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
}

#[tauri::command]
fn open_settings(app: AppHandle) {
    let _step = diagnostics::span(Phase::SettingsOpen);
    // the app is hidden after each reminder and a menu bar app is never the
    // active one; unhide and focus, or Settings opens behind the frontmost app
    #[cfg(target_os = "macos")]
    let _ = app.show();
    let window = app.get_webview_window("settings").or_else(|| {
        let builder = WebviewWindowBuilder::new(&app, "settings", WebviewUrl::App("index.html".into()))
            .title("Nudge")
            .inner_size(780.0, 580.0)
            .min_inner_size(700.0, 460.0)
            .center()
            .resizable(true)
            .maximizable(false)
            .minimizable(false);
        // one surface from the title bar down, with the desktop tinting through
        // the window material like the System Settings sidebar; it turns opaque
        // when the window is inactive or Reduce Transparency is on. the page
        // draws under the title bar, shows the section title and supplies the
        // drag strips (index.html)
        #[cfg(target_os = "macos")]
        let builder = {
            use tauri::window::{Effect, EffectState, EffectsBuilder};
            let builder = builder
                .title_bar_style(tauri::TitleBarStyle::Overlay)
                .hidden_title(true)
                // inside the floating sidebar, level with the section title
                .traffic_light_position(tauri::LogicalPosition::new(22.0, 24.0));
            // a transparent web view needs private WebKit keys, which the Mac
            // App Store build leaves out; without it the page is opaque
            #[cfg(feature = "private-api")]
            let builder = builder.transparent(true);
            builder.effects(
                EffectsBuilder::new()
                    .effect(Effect::Sidebar)
                    .state(EffectState::FollowsWindowActiveState)
                    .build(),
            )
        };
        builder.build().ok()
    });
    if let Some(window) = window {
        let _ = window.set_focus();
    }
}

fn main() {
    // A test override can name a shared folder. Never migrate its permissions.
    if test_data_dir().is_none() {
        if let Some(dir) = data_dir() {
            private_fs::tighten(&dir);
        }
    }
    diagnostics::init(data_dir());
    let app = tauri::Builder::default()
        .plugin(login_item::plugin())
        .manage(App {
            config: Mutex::new(Config::default()),
            schedule: Mutex::new(Schedule::new()),
            menu: Mutex::new(None),
            countdown_items: Mutex::new(Vec::new()),
            toggle_item: Mutex::new(None),
            tray: Mutex::new(None),
            pause_menu: Mutex::new(None),
            last_label: Mutex::new(String::new()),
            problems: Mutex::new(Problems::default()),
            deleted: Mutex::new(None),
            fades: Mutex::new(HashMap::new()),
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            set_config,
            set_nudge,
            add_nudge,
            delete_nudge,
            undo_delete,
            get_overlay,
            overlay_fade,
            close_overlay,
            snooze,
            set_enabled,
            preview_reminder,
            preview_sound,
            open_settings,
            open_credits,
            open_issue,
            diagnostics::get_diagnostics,
            diagnostics::set_diagnostics,
            diagnostics::review_diagnostics
        ])
        .on_window_event(|window, event| {
            // keep the first overlay window key-focused while a reminder is showing, so
            // that "any key to dismiss" keeps working without fighting the other overlays
            if matches!(event, tauri::WindowEvent::Focused(false))
                && window.label().starts_with("overlay-")
                && window.app_handle().state::<App>().schedule.lock().unwrap().showing.is_some()
            {
                let handle = window.app_handle().clone();
                let focus_handle = handle.clone();
                let _ = handle.run_on_main_thread(move || {
                    let primary = focus_handle
                        .state::<App>()
                        .schedule
                        .lock()
                        .unwrap()
                        .showing
                        .as_ref()
                        .and_then(|shown| shown.windows.first().cloned())
                        .unwrap_or_default();
                    if let Some(w) = focus_handle.get_webview_window(&primary) {
                        let _ = w.set_focus();
                    }
                });
            }
        })
        .setup(|app| {
            let _startup = diagnostics::span(Phase::Startup);
            // macOS only: hides the Dock icon. Windows and Linux have no such policy.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let handle = app.handle().clone();
            let (mut config, set_aside) = match load_config() {
                Ok(loaded) => loaded,
                Err(error) => {
                    println!("settings recovery failed: {error:?}");
                    app.state::<App>().problems.lock().unwrap().recovery_failed = true;
                    (Config::default(), None)
                }
            };
            app.state::<App>().problems.lock().unwrap().set_aside =
                set_aside.and_then(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()));
            // the login item can be removed outside the app (System Settings),
            // so trust the OS over the saved flag
            if let Ok(enabled) = login_item::is_enabled(&handle) {
                config.launch_at_login = enabled;
            }
            *app.state::<App>().config.lock().unwrap() = config;

            let countdown = MenuItem::with_id(
                &handle,
                "countdown",
                "Reminder in 30:00",
                false,
                None::<&str>,
            )?;
            let toggle = MenuItem::with_id(
                &handle,
                "toggle",
                "Turn Reminders Off",
                true,
                None::<&str>,
            )?;
            let break_now =
                MenuItem::with_id(&handle, "break-now", "Take a Break Now", true, None::<&str>)?;
            let pause = Submenu::with_items(
                &handle,
                "Pause Reminders",
                true,
                &[
                    &MenuItem::with_id(&handle, "pause-30", "For 30 Minutes", true, None::<&str>)?,
                    &MenuItem::with_id(&handle, "pause-60", "For 1 Hour", true, None::<&str>)?,
                    &MenuItem::with_id(&handle, "pause-120", "For 2 Hours", true, None::<&str>)?,
                ],
            )?;
            let settings = MenuItem::with_id(&handle, "settings", "Settings…", true, None::<&str>)?;
            // macOS: a plain item, so the app can be brought forward before the
            // panel opens (see show_about)
            #[cfg(target_os = "macos")]
            let about = MenuItem::with_id(&handle, "about", "About Nudge", true, None::<&str>)?;
            #[cfg(not(target_os = "macos"))]
            let about = PredefinedMenuItem::about(
                &handle,
                Some("About Nudge"),
                Some(tauri::menu::AboutMetadata {
                    name: Some("Nudge".into()),
                    version: Some(env!("CARGO_PKG_VERSION").into()),
                    credits: Some(ABOUT_CREDITS.into()),
                    icon: Some(tauri::include_image!("icons/128x128@2x.png")),
                    ..Default::default()
                }),
            )?;
            let quit = MenuItem::with_id(&handle, "quit", "Quit Nudge", true, None::<&str>)?;

            let menu = Menu::with_items(
                &handle,
                &[
                    &countdown,
                    &PredefinedMenuItem::separator(&handle)?,
                    &break_now,
                    &pause,
                    &toggle,
                    &PredefinedMenuItem::separator(&handle)?,
                    &settings,
                    &about,
                    &PredefinedMenuItem::separator(&handle)?,
                    &quit,
                ],
            )?;

            let tray = TrayIconBuilder::with_id("main")
                .icon(tauri::include_image!("icons/tray-on.png"))
                .icon_as_template(cfg!(target_os = "macos"))
                .menu(&menu)
                .show_menu_on_left_click(true)
                .tooltip("Nudge")
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "toggle" => toggle_reminders(app),
                    "break-now" => take_break_now(app),
                    "pause-30" | "pause-60" | "pause-120" => {
                        let minutes = event.id().as_ref()[6..].parse().unwrap_or(60);
                        pause_reminders(app, minutes);
                    }
                    "settings" => open_settings(app.clone()),
                    #[cfg(target_os = "macos")]
                    "about" => show_about(app),
                    "quit" => {
                        diagnostics::quit_started();
                        app.exit(0)
                    }
                    _ => {}
                })
                .build(&handle)?;

            #[cfg(target_os = "macos")]
            rest::watch(&tray);

            *app.state::<App>().menu.lock().unwrap() = Some(menu);
            *app.state::<App>().countdown_items.lock().unwrap() = vec![countdown];
            *app.state::<App>().toggle_item.lock().unwrap() = Some(toggle);
            *app.state::<App>().tray.lock().unwrap() = Some(tray);
            *app.state::<App>().pause_menu.lock().unwrap() = Some(pause);
            refresh_tray(app.app_handle());
            set_reminders(app.app_handle(), true);

            {
                let handle = handle.clone();
                std::thread::spawn(move || tick_loop(handle));
            }

            #[cfg(target_os = "macos")]
            {
                let key_handle = handle.clone();
                std::thread::spawn(move || global_key_listener(key_handle));
            }

            diagnostics::start(app.app_handle());
            #[cfg(target_os = "macos")]
            diagnostics::watch_terminate();
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building nudge");
    // run() is run_return() followed by process::exit(code) on every platform.
    // splitting them gives a place after Tauri's cleanup where a normal quit is
    // certain. RunEvent::Exit comes before the cleanup, so it is used only on
    // Windows, and only for a session end that never began a quit
    let code = app.run_return(|_app, event| {
        match event {
            tauri::RunEvent::ExitRequested { code, api, .. } => {
                if code.is_none() {
                    api.prevent_exit();
                } else {
                    diagnostics::quit_started();
                }
            }
            // on Windows, a logout or shutdown ends the event loop without
            // ExitRequested or a return from run_return, so the normal quit is
            // recorded here, from the same message that ends the session
            #[cfg(target_os = "windows")]
            tauri::RunEvent::Exit if !diagnostics::quitting() => diagnostics::mark_clean_exit(),
            _ => {}
        }
    });
    if code == 0 {
        diagnostics::mark_clean_exit();
    }
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::{
        chime_path, config_json, hms, load_from, restore_nudge, undo_into, Deleted, Problems, new_id, parse_config, replace_file, AlsoNow,
        Config, Nudge, NudgeState, OverlayState, PublicState, MAX_NUDGES,
    };
    use serde::Deserialize;

    #[test]
    fn values_from_the_file_are_held_to_what_settings_allows() {
        // a hand-edited file: an interval of 0 would reopen the reminder on every tick
        let text = r#"{"enabled_on_wake":true,"reset_on_wake":true,"launch_at_login":false,
            "count_total":0,"menu_bar_timer":"sometimes","nudges":[{"id":1,"interval_secs":0,
            "auto_dismiss_secs":99999,"snooze_mins":500,"style":"neon","layout":"spiral",
            "symbol":"skull","text_size":"huge","sound":"klaxon","animation":"confetti"}]}"#;
        let config = parse_config(text).unwrap();
        let nudge = &config.nudges[0];
        assert_eq!(nudge.interval_secs, 5 * 60);
        assert_eq!(nudge.auto_dismiss_secs, 600);
        assert_eq!(nudge.snooze_mins, 30);
        let defaults = Nudge::default();
        assert_eq!(nudge.style, defaults.style);
        assert_eq!(nudge.layout, defaults.layout);
        assert_eq!(nudge.symbol, defaults.symbol);
        assert_eq!(nudge.text_size, defaults.text_size);
        assert_eq!(nudge.sound, defaults.sound);
        assert_eq!(nudge.animation, defaults.animation);
        assert_eq!(config.menu_bar_timer, "never");

        let long = r#"{"nudges":[{"id":1,"interval_secs":999999}]}"#;
        assert_eq!(parse_config(long).unwrap().nudges[0].interval_secs, 8 * 60 * 60);
    }

    #[test]
    fn a_file_without_an_animation_gets_the_calm_fade_and_a_chosen_one_is_kept() {
        let old = parse_config(r#"{"nudges":[{"id":1,"style":"dusk"}]}"#).unwrap();
        assert_eq!(old.nudges[0].animation, "calm");
        let chosen = parse_config(r#"{"nudges":[{"id":1,"animation":"bloom"},{"id":2,"animation":"whisper"}]}"#).unwrap();
        assert_eq!(chosen.nudges[0].animation, "bloom");
        assert_eq!(chosen.nudges[1].animation, "whisper");
    }

    #[test]
    fn a_file_with_too_many_nudges_keeps_the_first_eight() {
        let nudges: Vec<String> = (1..=12).map(|id| format!(r#"{{"id":{id}}}"#)).collect();
        let text = format!(r#"{{"nudges":[{}]}}"#, nudges.join(","));
        let config = parse_config(&text).unwrap();
        assert_eq!(config.nudges.len(), MAX_NUDGES);
        assert_eq!(config.nudges.last().unwrap().id, 8);
    }

    #[test]
    fn a_file_missing_top_level_fields_still_loads() {
        let config = parse_config(r#"{"nudges":[{"id":4,"message":"water"}]}"#).unwrap();
        assert_eq!(config.nudges[0].message, "water");
        assert!(config.enabled_on_wake);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_kept_aside_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("nudge-load-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");

        // no file yet: defaults, and nothing set aside
        assert_eq!(load_from(&path).unwrap(), (Config::default(), None));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        std::fs::write(&path, "{ not json").unwrap();
        let (config, kept) = load_from(&path).unwrap();
        assert_eq!(config, Config::default());
        assert!(!path.exists(), "the unreadable file must be moved, so a save can't destroy it");
        let kept = kept.expect("it says where the file went");
        assert!(kept.file_name().unwrap().to_string_lossy().starts_with("config.json.bad-"));
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "{ not json");

        // a file in another text encoding is set aside too, under a name that
        // doesn't replace the first one even within the same second
        std::fs::write(&path, b"{\"nudges\":[{\"message\":\"caf\xe9\"}]}").unwrap();
        let (_, second) = load_from(&path).unwrap();
        let second = second.expect("a non-UTF-8 file is set aside");
        assert_ne!(second, kept);
        assert!(kept.exists() && second.exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_recovery_is_distinct_from_missing_settings() {
        // A regular file cannot contain config.json or its recovery file.
        let parent = std::env::current_exe().unwrap();
        assert!(load_from(&parent.join("config.json")).is_err());
        let problems = Problems { recovery_failed: true, ..Problems::default() };
        assert!(problems.text().unwrap().contains("Reminder changes last only until you quit"));
    }

    #[test]
    fn a_save_after_failed_recovery_preserves_the_original_bytes() {
        let dir = std::env::temp_dir().join(format!("nudge-protected-save-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.json");
        let original = b"unreadable settings: \xff";
        std::fs::write(&path, original).unwrap();
        replace_file(&path, "new settings", true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap().as_slice(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_save_outranks_a_failed_login_item_and_clears_once_fixed() {
        let mut problems = Problems::default();
        assert_eq!(problems.text(), None);
        problems.login_item = Some(super::login_item::problem_text("any failure"));
        assert!(problems.text().unwrap().contains("Open at login"));
        problems.set_aside = Some("config.json.bad-1".into());
        assert!(problems.text().unwrap().contains("config.json.bad-1"));
        problems.save = true;
        assert!(problems.text().unwrap().contains("couldn’t be saved"));
        problems.set_aside = None;
        problems.save = false;
        problems.login_item = None;
        assert_eq!(problems.text(), None);
    }

    #[test]
    fn report_destination_has_no_report_or_query_parameters() {
        assert_eq!(super::ISSUE_URL, "https://github.com/weskcode/nudge/issues/new");
    }

    #[test]
    fn browser_launcher_start_failure_reaches_settings() {
        let error = std::io::Error::new(std::io::ErrorKind::NotFound, "launcher missing");
        assert_eq!(super::browser_result(Err(error)), Err("launcher missing".into()));
    }

    #[test]
    fn browser_launcher_exit_status_reaches_settings() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;
        use std::process::ExitStatus;
        assert!(super::browser_result(Ok(ExitStatus::from_raw(0))).is_ok());
        assert!(super::browser_result(Ok(ExitStatus::from_raw(256))).is_err());
    }

    #[test]
    fn an_undone_delete_puts_the_nudge_back_where_it_was() {
        let mut config = Config { nudges: (1..=3).map(|id| Nudge { id, ..Nudge::default() }).collect(), ..Config::default() };
        let gone = config.nudges.remove(1);
        assert_eq!(restore_nudge(&mut config, gone.clone(), 1), Some(2));
        assert_eq!(config.nudges.iter().map(|n| n.id).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(config.nudges[1], gone);
    }

    #[test]
    fn an_undone_delete_takes_a_fresh_id_if_its_own_was_reused() {
        let mut config = Config { nudges: vec![Nudge { id: 1, ..Nudge::default() }, Nudge { id: 2, ..Nudge::default() }], ..Config::default() };
        let gone = Nudge { id: 2, message: "water".into(), ..Nudge::default() };
        assert_eq!(restore_nudge(&mut config, gone, 9), Some(3), "id 2 is taken; it goes at the end");
        assert_eq!(config.nudges[2].message, "water");
    }

    #[test]
    fn undo_turns_back_off_the_nudge_the_delete_switched_on() {
        // A and B, B off; deleting A left B alone, so it was switched on
        let mut config = Config { nudges: vec![Nudge { id: 2, enabled: true, ..Nudge::default() }], ..Config::default() };
        let a = Nudge { id: 1, interval_secs: 600, ..Nudge::default() };
        let deleted = Deleted { nudge: a, index: 0, forced_on: Some(2) };
        let (id, timer, off) = undo_into(&mut config, deleted).unwrap();
        assert_eq!((id, timer, off), (1, Some(std::time::Duration::from_secs(600)), Some(2)));
        assert!(config.nudges[0].enabled && !config.nudges[1].enabled);
    }

    #[test]
    fn an_undone_delete_respects_the_limit() {
        let mut config = Config { nudges: (1..=MAX_NUDGES as u32).map(|id| Nudge { id, ..Nudge::default() }).collect(), ..Config::default() };
        assert_eq!(restore_nudge(&mut config, Nudge { id: 99, ..Nudge::default() }, 0), None);
        assert_eq!(config.nudges.len(), MAX_NUDGES);
    }

    #[test]
    fn chime_goes_in_the_users_own_cache_folder() {
        // never the shared temp folder, where on Linux another user could
        // plant a link at a fixed name and have the chime written through it
        let path = chime_path().unwrap();
        assert!(path.starts_with(dirs::cache_dir().unwrap().join("nudge")));
        assert!(!path.starts_with(std::env::temp_dir()));
        assert!(path.parent().unwrap().is_dir());
    }

    #[test]
    fn config_from_0_1_0_loads_with_new_defaults() {
        // a config.json written by 0.1.0, before any customization options existed
        let old = r#"{"interval_secs":2700,"message":"stretch","enabled_on_wake":false,
            "reset_on_wake":true,"play_sound":false,"launch_at_login":true,"count_total":52}"#;
        let config = parse_config(old).expect("old config must still load");
        assert_eq!(config.count_total, 52);
        assert!(!config.enabled_on_wake);
        assert!(config.launch_at_login);
        assert_eq!(config.menu_bar_timer, "never");
        assert_eq!(config.nudges.len(), 1);
        let nudge = &config.nudges[0];
        assert_eq!(nudge.id, 1);
        assert!(nudge.enabled);
        assert_eq!(nudge.interval_secs, 2700);
        assert_eq!(nudge.message, "stretch");
        assert!(!nudge.play_sound);
        assert_eq!(nudge.auto_dismiss_secs, 0);
        assert!(nudge.break_ideas);
        assert_eq!(nudge.style, "frosted");
        assert_eq!(nudge.text_size, "standard");
        assert!(nudge.show_counts);
        assert_eq!(nudge.sound, "chime");
        assert_eq!(nudge.snooze_mins, 5);
        assert_eq!(nudge.layout, "classic");
        assert_eq!(nudge.symbol, "figure");
    }

    #[test]
    fn config_from_0_2_0_becomes_the_first_nudge() {
        let old = r#"{"interval_secs":5400,"message":"Time to step away","enabled_on_wake":true,
            "reset_on_wake":true,"play_sound":false,"launch_at_login":true,"count_total":63,
            "auto_dismiss_secs":0,"break_ideas":true,"style":"frosted","text_size":"standard",
            "show_counts":true,"sound":"chime","snooze_mins":5,"menu_bar_timer":"always",
            "layout":"card"}"#;
        let config = parse_config(old).expect("0.2.0 config must load");
        assert_eq!(config.count_total, 63);
        assert!(config.launch_at_login);
        assert_eq!(config.menu_bar_timer, "always");
        let expected = Nudge {
            interval_secs: 5400,
            play_sound: false,
            layout: "card".into(),
            ..Nudge::default()
        };
        assert_eq!(config.nudges, vec![expected]);
    }

    #[test]
    fn saved_config_loads_back_unchanged() {
        let mut config = Config { count_total: 9, ..Config::default() };
        config.menu_bar_timer = "last5".into();
        config.nudges.push(Nudge {
            id: 4,
            enabled: false,
            message: "Drink some water".into(),
            symbol: "drop".into(),
            interval_secs: 1200,
            style: "ocean".into(),
            ..Nudge::default()
        });
        let text = serde_json::to_string_pretty(&config_json(&config)).unwrap();
        assert_eq!(parse_config(&text), Some(config));
    }

    #[test]
    fn a_lone_nudge_is_always_on() {
        let text = r#"{"enabled_on_wake":true,"reset_on_wake":true,"launch_at_login":false,
            "count_total":0,"nudges":[{"id":3,"enabled":false,"message":"water"}]}"#;
        let config = parse_config(text).unwrap();
        assert_eq!(config.nudges.len(), 1);
        assert_eq!(config.nudges[0].id, 3);
        assert!(config.nudges[0].enabled);
    }

    #[test]
    fn repeated_or_missing_ids_become_unique() {
        let text = r#"{"enabled_on_wake":true,"reset_on_wake":true,"launch_at_login":false,
            "count_total":0,"nudges":[{"id":2,"message":"a"},{"id":2,"message":"b"},
            {"message":"c"},{"message":"d"}]}"#;
        let config = parse_config(text).unwrap();
        let loaded: Vec<(u32, &str)> =
            config.nudges.iter().map(|n| (n.id, n.message.as_str())).collect();
        assert_eq!(loaded, vec![(2, "a"), (3, "b"), (1, "c"), (4, "d")]);
    }

    #[test]
    fn ids_at_the_top_of_the_range_stay_unique() {
        let text = serde_json::json!({
            "enabled_on_wake": true, "reset_on_wake": true, "launch_at_login": false,
            "count_total": 0,
            "nudges": [
                {"id": u32::MAX, "message": "a"},
                {"id": u32::MAX, "message": "b"},
                {"id": 0, "message": "c"}
            ]
        })
        .to_string();
        let config = parse_config(&text).unwrap();
        let loaded: Vec<(u32, &str)> =
            config.nudges.iter().map(|n| (n.id, n.message.as_str())).collect();
        assert_eq!(loaded, vec![(u32::MAX, "a"), (1, "b"), (0, "c")]);
        // the next nudge added takes a free id rather than wrapping to 0
        assert_eq!(new_id(&config.nudges), 2);
    }

    #[test]
    fn a_failed_save_keeps_the_old_settings() {
        let dir = std::env::temp_dir().join(format!("nudge-save-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");

        replace_file(&path, "old", false).unwrap();
        replace_file(&path, "new", false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert!(!dir.join("config.json.tmp").exists());

        // a directory where the temp file goes makes the write fail
        std::fs::create_dir(dir.join("config.json.tmp")).unwrap();
        assert!(replace_file(&path, "lost", false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");

        // a directory in the file's place makes the rename fail after the
        // write, and the temp file that was written is removed
        let blocked = dir.join("blocked.json");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("inside"), "").unwrap();
        assert!(replace_file(&blocked, "lost", false).is_err());
        assert!(!dir.join("blocked.json.tmp").exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    // the Config struct as 0.2.0 declared it, to check that going back to that
    // build still reads the file this one writes
    #[derive(Deserialize)]
    #[allow(dead_code)]
    struct Config020 {
        interval_secs: u32,
        message: String,
        enabled_on_wake: bool,
        reset_on_wake: bool,
        play_sound: bool,
        launch_at_login: bool,
        count_total: u32,
        #[serde(default)]
        auto_dismiss_secs: u32,
        break_ideas: bool,
        style: String,
        text_size: String,
        show_counts: bool,
        sound: String,
        snooze_mins: u32,
        menu_bar_timer: String,
        layout: String,
    }

    #[test]
    fn older_builds_still_read_the_first_nudge() {
        let mut config = Config { count_total: 63, ..Config::default() };
        config.nudges[0] = Nudge {
            message: "stretch".into(),
            interval_secs: 2700,
            style: "dusk".into(),
            layout: "ring".into(),
            play_sound: false,
            ..Nudge::default()
        };
        config.nudges.push(Nudge {
            id: 2,
            message: "water".into(),
            ..Nudge::default()
        });
        let old: Config020 =
            serde_json::from_value(config_json(&config)).expect("0.2.0 must read the new file");
        assert_eq!(old.message, "stretch");
        assert_eq!(old.interval_secs, 2700);
        assert_eq!(old.style, "dusk");
        assert_eq!(old.layout, "ring");
        assert!(!old.play_sound);
        assert_eq!(old.count_total, 63);
    }

    #[test]
    fn public_state_lists_each_nudge_with_its_countdown() {
        let state = PublicState {
            enabled_on_wake: true,
            reset_on_wake: true,
            launch_at_login: false,
            menu_bar_timer: "never".into(),
            enabled: true,
            showing: false,
            problem: None,
            nudges: vec![NudgeState {
                nudge: Nudge::default(),
                remaining_secs: 42,
            }],
        };
        let json = serde_json::to_value(state).unwrap();
        for key in [
            "enabled_on_wake", "reset_on_wake", "launch_at_login", "menu_bar_timer",
            "enabled", "showing", "problem",
        ] {
            assert!(json.get(key).is_some(), "missing {key}");
        }
        let nudge = &json["nudges"][0];
        for key in [
            "id", "enabled", "message", "symbol", "interval_secs", "play_sound",
            "auto_dismiss_secs", "style", "snooze_mins", "layout", "remaining_secs",
        ] {
            assert!(nudge.get(key).is_some(), "missing nudge {key}");
        }
        assert_eq!(nudge["remaining_secs"], 42);
    }

    #[test]
    fn overlay_state_is_flat_for_the_reminder_page() {
        let state = OverlayState {
            look: Nudge::default(),
            also: vec![AlsoNow {
                message: "Drink some water".into(),
                symbol: "drop".into(),
            }],
            count_total: 7,
        };
        let json = serde_json::to_value(state).unwrap();
        for key in [
            "message", "symbol", "style", "layout", "text_size", "break_ideas", "snooze_mins",
            "auto_dismiss_secs", "animation", "count_total",
        ] {
            assert!(json.get(key).is_some(), "missing {key}");
        }
        assert_eq!(json["also"][0]["symbol"], "drop");
    }

    #[test]
    fn countdown_hides_hours_under_an_hour() {
        assert_eq!(hms(0), "0:00");
        assert_eq!(hms(59), "0:59");
        assert_eq!(hms(30 * 60), "30:00");
        assert_eq!(hms(3599), "59:59");
    }

    #[test]
    fn countdown_shows_hours_from_an_hour() {
        assert_eq!(hms(3600), "1:00:00");
        assert_eq!(hms(90 * 60 + 5), "1:30:05");
    }

    #[test]
    fn the_clock_is_ticking_whenever_the_menu_bar_shows_a_countdown() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let mut schedule = super::Schedule::new();
        schedule.on = true;
        schedule.resume(&[(1, Duration::from_secs(1800))], now);
        for mode in super::MENU_BAR_TIMERS {
            for passed in 0..=1800 {
                let at = now + Duration::from_secs(passed);
                if super::menu_bar_title(mode, &schedule, at).is_some() {
                    assert!(schedule.quiet_for(super::tick_lead(mode), at).is_zero(), "{mode} at {passed}s");
                }
            }
        }
    }

    #[test]
    fn a_rest_ends_well_before_a_nudge_is_due_or_the_countdown_appears() {
        use std::time::{Duration, Instant};
        // room for macOS to end a rest late
        let late = Duration::from_secs(10);
        let now = Instant::now();
        let mut schedule = super::Schedule::new();
        schedule.on = true;
        schedule.resume(&[(1, Duration::from_secs(1800))], now);
        for (mode, needed) in [("never", 1800), ("last5", 1500)] {
            let needed = now + Duration::from_secs(needed);
            let mut at = now;
            while at < needed {
                let rest = schedule.quiet_for(super::tick_lead(mode), at);
                assert!(rest.is_zero() || at + rest + late <= needed, "{mode}: {rest:?} is too long");
                at += Duration::from_secs(1);
            }
        }
    }
}
