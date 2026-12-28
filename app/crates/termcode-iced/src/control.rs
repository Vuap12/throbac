//! What Claude asks the running app to do through throbac's MCP server (mcp.rs): change one of
//! some settings, a workspace's profile, sound and auto-continue, or which workspace or tab shows.
//!
//! The server is another process, so a request goes through an owner-only folder,
//! `<status dir>/control/`: it writes `<time>-<pid>.json`, the app takes it on its next `Tick`,
//! acts and writes `<time>-<pid>.reply`. Nothing listens on the network. The app checks every
//! request itself; it doesn't rely on what the server let through.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iced::Task;
use serde_json::{Value, json};
use termcode_core::workspace::{Profile, Sound, State, Store};

use crate::{App, Message, modal, profile, profile_colour, profile_icon, relay, settings, show_tab, tab_name};

/// A request older than this is dropped: throbac wasn't running when it was made, and its asker
/// has been told so. Well under `WAIT`, so the app never acts on one the server gave up on.
const MAX_AGE: Duration = Duration::from_secs(8);
/// How long the server waits for the app's answer (it looks once a second).
pub const WAIT: Duration = Duration::from_secs(12);
/// Replies nobody read, and other leftovers, go after this.
const KEEP: Duration = Duration::from_secs(60);
/// The user counts as typing this long after a key.
const TYPING: Duration = Duration::from_secs(5);

/// The tools this module carries out.
pub const TOOLS: [&str; 4] = ["set_setting", "set_workspace", "switch_workspace", "switch_tab"];

/// When a key was last pressed in throbac's window (Unix milliseconds).
static LAST_KEY: AtomicU64 = AtomicU64::new(0);

fn now() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}

/// A key was pressed. Called as a match guard in the window's event listener, so no message and
/// no redraw for it; always false, so the listener goes on to handle the key.
pub fn key_pressed() -> bool {
    LAST_KEY.store(now().as_millis() as u64, Ordering::Relaxed);
    false
}

/// The requests' folder in throbac's data folder.
pub fn dir(data: &Path) -> PathBuf {
    data.join("status").join("control")
}

/// The server's side: hands `tool` to the app and waits up to `wait` for its answer.
pub fn ask(dir: &Path, tool: &str, args: &Value, wait: Duration) -> Result<String, String> {
    let tab = std::env::var(relay::TAB_ENV).ok().and_then(|t| t.parse::<u64>().ok());
    let name = format!("{:024}-{}", now().as_nanos(), std::process::id());
    let (request, reply) = (dir.join(format!("{name}.json")), dir.join(format!("{name}.reply")));
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
        .and_then(|()| termcode_chat::doc::atomic_write(&request, json!({"tool": tool, "args": args, "tab": tab}).to_string().as_bytes()))
        .map_err(|e| format!("Couldn't hand this to throbac: {e}"))?;
    let end = Instant::now() + wait;
    while Instant::now() < end {
        if let Ok(text) = std::fs::read_to_string(&reply) {
            let _ = std::fs::remove_file(&reply);
            let v: Value = serde_json::from_str(&text).unwrap_or_default();
            let said = v["text"].as_str().unwrap_or("throbac's answer wasn't readable.").to_owned();
            return if v["ok"] == true { Ok(said) } else { Err(said) };
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // Still there: nobody took it.
    Err(if std::fs::remove_file(&request).is_ok() {
        "throbac isn't running, so nothing changed. Ask the user to open it, then try again.".into()
    } else {
        "throbac took this but hasn't answered. Look at get_settings or list_workspaces before trying again.".into()
    })
}

/// The app's side: the requests waiting in `dir`, oldest first, each taken once (its file goes).
fn take(dir: &Path) -> Vec<(String, Value)> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let now = now().as_nanos();
    let mut out = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        // None: not one of ours, or from the future.
        let age = name.trim_start_matches('.').split('-').next().and_then(|t| t.parse::<u128>().ok()).and_then(|t| now.checked_sub(t));
        let age = age.map(|a| Duration::from_nanos(a.min(u64::MAX.into()) as u64));
        let request = name.strip_suffix(".json").filter(|_| !name.starts_with('.'));
        match (request, age) {
            (Some(stem), Some(a)) if a <= MAX_AGE => {
                let text = std::fs::read_to_string(e.path()).unwrap_or_default();
                // Only one that could be removed: else it would run again every second.
                if std::fs::remove_file(e.path()).is_ok()
                    && let Ok(v) = serde_json::from_str(&text)
                {
                    out.push((stem.to_owned(), v));
                }
            }
            (None, Some(a)) if a <= KEEP => {}
            _ => drop(std::fs::remove_file(e.path())),
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn answer(dir: &Path, name: &str, r: &Result<String, String>) {
    let (Ok(text) | Err(text)) = r;
    let v = json!({"ok": r.is_ok(), "text": text});
    if let Err(e) = termcode_chat::doc::atomic_write(&dir.join(format!("{name}.reply")), v.to_string().as_bytes()) {
        crate::log::warn!("mcp", "couldn't answer a request: {e}");
    }
}

/// Every `Tick`: carries out what came in and answers it.
pub fn tick(app: &mut App) -> Task<Message> {
    let Some(dir) = crate::log::dir().map(|d| dir(&d)) else { return Task::none() };
    let mut tasks = Vec::new();
    for (name, v) in take(&dir) {
        let tool = v["tool"].as_str().unwrap_or_default();
        let r = act(app, tool, &v["args"], v["tab"].as_u64()).map(|(said, task)| {
            tasks.push(task);
            said
        });
        crate::log::info!(
            "mcp",
            "{} from Claude: {}",
            if TOOLS.contains(&tool) { tool } else { "unknown tool" },
            if r.is_ok() { "done" } else { "refused" }
        );
        answer(&dir, &name, &r);
    }
    Task::batch(tasks)
}

/// Carries out one request (`tab`: the throbac tab its Claude runs in): what to tell Claude, or
/// why not. Every change says so in the app.
fn act(app: &mut App, tool: &str, args: &Value, tab: Option<u64>) -> Result<(String, Task<Message>), String> {
    match tool {
        "set_setting" => {
            only(args, &["setting", "value"])?;
            let key = args["setting"].as_str().unwrap_or_default();
            let config = app.config.with_change(key, &args["value"])?;
            let said = config
                .for_claude()
                .lines()
                .find_map(|l| l.strip_prefix(&format!("- {key} = "))?.split_once(": ").map(|(v, _)| v.to_owned()));
            let said = format!("{key} = {}", said.unwrap_or_default());
            if config == app.config {
                return Ok((format!("Nothing to change: {said} already."), Task::none()));
            }
            let zoom = (config.zoom != app.config.zoom).then_some(config.zoom);
            let task = crate::settings_effect(app, settings::Effect::Config(config));
            if let Some(z) = zoom {
                app.set_zoom(z.map_or(app.default_zoom, |z| z as f32 / 100.0));
                app.zoom_custom = z.is_some();
            }
            app.save_config();
            let toast = app.toasts.push("Claude changed a setting", format!("• {said}\n• Settings (Ctrl+,) changes it back"), false);
            Ok((format!("Done: {said}."), Task::batch([task, toast])))
        }
        "set_workspace" => set_workspace(app, args, tab),
        "switch_workspace" => {
            only(args, &["workspace"])?;
            let ws = open_workspace(&app.store, args, None)?;
            let name = app.store.get(ws).map(|w| w.name.clone()).unwrap_or_default();
            if app.store.current == Some(ws) {
                return Ok((format!("{name} is on screen already."), Task::none()));
            }
            // Showing an empty one would start a Claude in it.
            if app.store.get(ws).is_some_and(|w| w.tabs.is_empty()) {
                return Err(format!("{name} has no tabs to show. The user can add one."));
            }
            in_the_way(app)?;
            app.store.switch(ws);
            app.show();
            app.save();
            Ok((format!("Done: {name} is on screen."), app.toasts.push(format!("Claude switched to {name}"), "", false)))
        }
        "switch_tab" => {
            only(args, &["tab"])?;
            let (id, name) = open_tab(&app.store, args)?;
            if app.shown == Some(id) {
                return Ok((format!("{name} is on screen already."), Task::none()));
            }
            in_the_way(app)?;
            show_tab(app, id);
            Ok((format!("Done: {name} is on screen."), app.toasts.push(format!("Claude switched to {name}"), "", false)))
        }
        _ => Err(format!("throbac doesn't know the tool {tool:?}. It may be older than its MCP server: restart it.")),
    }
}

/// A workspace's profile, and its own auto-continue and sound. Everything is checked first, so
/// a wrong value changes nothing.
fn set_workspace(app: &mut App, args: &Value, tab: Option<u64>) -> Result<(String, Task<Message>), String> {
    only(args, &["workspace", "profile", "auto_continue", "sound"])?;
    let ws = open_workspace(&app.store, args, tab)?;
    let (name, had) = app.store.get(ws).map(|w| (w.name.clone(), w.profile)).unwrap_or_default();
    let (pr, auto, sound) = overrides(args, had)?;
    let mut said = Vec::new();
    let new_profile = pr.filter(|p| app.apply_profile(ws, *p));
    if let Some(p) = new_profile {
        said.push(format!("Profile: {}", p.title()));
    }
    if let Some(on) = auto
        && let Some(w) = app.store.get_mut(ws)
        && w.auto_continue != on
    {
        w.auto_continue = on;
        said.push(format!("Auto-continue: {}", on.map_or("as Settings says", |on| if on { "on here" } else { "off here" })));
    }
    if let Some(s) = sound
        && app.store.set_sound(ws, s)
    {
        let how = match s {
            Sound::Follow => "as Settings says",
            Sound::Muted => "muted here",
            Sound::Always => "always on here",
        };
        said.push(format!("Sounds: {how}"));
    }
    if said.is_empty() {
        return Ok((format!("Nothing to change: {name} is set like that already."), Task::none()));
    }
    app.save();
    app.hush_alert();
    let shown = app.store.get(ws).map_or(had, |w| w.profile);
    let done = format!("Done, in {name}: {}.", said.join("; "));
    // Only the profile: what it sets, as when the user picks one.
    let (title, body) = match new_profile {
        Some(p) if said.len() == 1 => {
            (format!("Claude set {name} to {}", p.title()), profile::bullets(p).iter().map(|b| (*b).to_string()).collect())
        }
        _ => (format!("Claude changed {name}"), said),
    };
    let body = body.iter().map(|b| format!("• {b}")).collect::<Vec<_>>().join("\n");
    Ok((done, app.toasts.push_icon((profile_icon(shown), profile_colour(shown)), title, body)))
}

type Overrides = (Option<Profile>, Option<Option<bool>>, Option<Sound>);

/// `set_workspace`'s values, None for one that wasn't given; `had` is the profile it has now.
fn overrides(args: &Value, had: Profile) -> Result<Overrides, String> {
    let given = |k: &str| (!args[k].is_null()).then(|| word(&args[k]).unwrap_or_default());
    let pr = given("profile")
        .map(|p| {
            Profile::ALL.into_iter().find(|x| x.title().eq_ignore_ascii_case(&p)).ok_or("profile is standard, heavy, research or tasking.")
        })
        .transpose()?;
    let auto = given("auto_continue")
        .map(|a| match a.as_str() {
            "on" | "true" => Ok(Some(true)),
            "off" | "false" => Ok(Some(false)),
            "follow" => Ok(None),
            _ => Err("auto_continue is on, off, or follow (as Settings says)."),
        })
        .transpose()?;
    let sound = given("sound")
        .map(|s| match s.as_str() {
            "follow" => Ok(Sound::Follow),
            "muted" => Ok(Sound::Muted),
            "always" if pr.unwrap_or(had) == Profile::Tasking => Ok(Sound::Always),
            "always" => Err("Always-on sounds are only for a Tasking workspace."),
            _ => Err("sound is follow (as Settings says), muted, or always (Tasking only)."),
        })
        .transpose()?;
    if pr.is_none() && auto.is_none() && sound.is_none() {
        return Err("Say what to change: profile, auto_continue or sound.".into());
    }
    Ok((pr, auto, sound))
}

/// Why the shown tab can't change under the user right now.
fn in_the_way(app: &App) -> Result<(), String> {
    let typing = now().saturating_sub(Duration::from_millis(LAST_KEY.load(Ordering::Relaxed))) < TYPING;
    let why = if app.window_focused && typing {
        "the user is typing in throbac"
    } else if app.dialog_open() {
        "the user has a dialog or menu open in throbac"
    } else if app.voice.dictation.is_some() {
        "the user is dictating in throbac"
    } else {
        return Ok(());
    };
    Err(format!("Not switched: {why}. Tell them where to look, or try again in a moment."))
}

/// Refuses names the tool doesn't take, rather than leaving out part of what was asked.
fn only(args: &Value, names: &[&str]) -> Result<(), String> {
    match args.as_object().and_then(|o| o.keys().find(|k| !names.contains(&k.as_str()))) {
        Some(k) => Err(format!("This tool doesn't take {k:?}. It takes: {}.", names.join(", "))),
        None => Ok(()),
    }
}

/// A name or an id, as text; None for an empty or missing one.
fn word(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_owned()).filter(|s| !s.is_empty()),
        Value::Number(_) | Value::Bool(_) => Some(v.to_string()),
        _ => None,
    }
}

/// The one of `all` (id, name, its line in a list) that `want` names: by id, else by name.
fn pick(what: &str, want: &str, all: &[(u64, String, String)]) -> Result<u64, String> {
    if let Some((id, ..)) = all.iter().find(|(id, ..)| id.to_string() == want) {
        return Ok(*id);
    }
    let hits: Vec<_> = all.iter().filter(|(_, name, _)| name.to_lowercase() == want.to_lowercase()).collect();
    let lines = |l: &[&(u64, String, String)]| l.iter().take(30).map(|(id, _, line)| format!("\n- id {id}: {line}")).collect::<String>();
    match hits[..] {
        [(id, ..)] => Ok(*id),
        [] => Err(format!("No {what} is called {want:?}. There are:{}", lines(&all.iter().collect::<Vec<_>>()))),
        _ => Err(format!("{} {what}s are called {want:?}. Use an id:{}", hits.len(), lines(&hits))),
    }
}

/// The open workspace `args` names; without one, the one with tab `tab`.
fn open_workspace(store: &Store, args: &Value, tab: Option<u64>) -> Result<u64, String> {
    let id = match word(&args["workspace"]) {
        Some(want) => {
            let all: Vec<_> =
                store.workspaces.iter().map(|w| (w.id, w.name.clone(), format!("{} · {}", w.name, w.root.display()))).collect();
            pick("workspace", &want, &all)?
        }
        None => tab
            .and_then(|t| store.workspace_of(t))
            .map(|w| w.id)
            .ok_or("Say which workspace: its id or name (list_workspaces shows them).")?,
    };
    match store.get(id) {
        Some(w) if w.state == State::Open => Ok(id),
        _ => Err("That workspace is closed. The user can reopen it in throbac.".into()),
    }
}

/// The tab `args` names, in an open workspace, and its name.
fn open_tab(store: &Store, args: &Value) -> Result<(u64, String), String> {
    let want = word(&args["tab"]).ok_or("Say which tab: its id or name (list_workspaces shows them).")?;
    let home = modal::home();
    let all: Vec<_> = store
        .workspaces
        .iter()
        .filter(|w| w.state == State::Open)
        .flat_map(|w| w.tabs.iter().map(|t| (t.id, tab_name(t, &home), format!("{} in {}", tab_name(t, &home), w.name))))
        .collect();
    let id = pick("tab", &want, &all)?;
    Ok((id, all.into_iter().find(|t| t.0 == id).map(|t| t.1).unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(tag: &str) -> PathBuf {
        let d = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../target/test-tmp/control-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// A request reaches the app once and its answer comes back; one nobody takes is withdrawn.
    #[test]
    fn asks_and_answers() {
        let d = folder("ask");
        let app = d.clone();
        let app = std::thread::spawn(move || {
            for _ in 0..200 {
                if let Some((name, v)) = take(&app).pop() {
                    assert!(take(&app).is_empty(), "taken once");
                    answer(&app, &name, &if v["tool"] == "good" { Ok(format!("got {}", v["args"]["n"])) } else { Err("no".into()) });
                    if v["tool"] != "good" {
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        assert_eq!(ask(&d, "good", &json!({"n": 3}), Duration::from_secs(5)), Ok("got 3".into()));
        assert_eq!(ask(&d, "bad", &json!({}), Duration::from_secs(5)), Err("no".into()));
        app.join().unwrap();
        assert!(ask(&d, "good", &json!({}), Duration::from_millis(60)).unwrap_err().contains("isn't running"));
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0, "nothing left behind");
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&d).unwrap().permissions()) & 0o777, 0o700);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Made while throbac was closed, from the future, or not a request: dropped, never run.
    #[test]
    fn old_and_odd_files_are_dropped() {
        let d = folder("old");
        std::fs::create_dir_all(&d).unwrap();
        let at = |secs: i64| format!("{:024}", now().as_nanos() as i128 + i128::from(secs) * 1_000_000_000);
        for name in [
            format!("{}-1.json", at(-30)),
            format!("{}-1.json", at(600)),
            "x.json".into(),
            format!("{}-1.reply", at(-90)),
            format!("{}-2.reply", at(-5)),
        ] {
            std::fs::write(d.join(name), r#"{"tool":"set_setting"}"#).unwrap();
        }
        std::fs::write(d.join(format!("{}-3.json", at(-1))), "not json").unwrap();
        assert_eq!(take(&d), []);
        let left: Vec<String> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(matches!(&left[..], [one] if one.ends_with("-2.reply")), "a reply still being waited for stays: {left:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// By id, by name, by the tab Claude runs in; two of a name are listed for Claude to choose.
    #[test]
    fn names_and_ids() {
        let mut s = Store::default();
        let a = s.create(Path::new("/p/shop"), None);
        let b = s.create(Path::new("/p/blog"), None);
        let ws = |s: &Store, v: Value, tab| open_workspace(s, &json!({"workspace": v}), tab);
        assert_eq!(ws(&s, json!("SHOP"), None), Ok(a));
        assert_eq!(ws(&s, json!(b), None), Ok(b));
        assert_eq!(ws(&s, json!(b.to_string()), None), Ok(b));
        let tab = s.get(b).unwrap().tabs[0].id;
        assert_eq!(ws(&s, Value::Null, Some(tab)), Ok(b), "this workspace");
        assert!(ws(&s, Value::Null, None).unwrap_err().contains("Say which"), "never a guess");
        assert!(ws(&s, json!("nope"), None).unwrap_err().contains(&format!("id {a}: shop")));
        s.get_mut(b).unwrap().name = "Shop".into();
        let two = ws(&s, json!("shop"), None).unwrap_err();
        assert!(two.contains(&format!("id {a}: shop · /p/shop")) && two.contains(&format!("id {b}: Shop · /p/blog")), "{two}");
        s.get_mut(a).unwrap().tabs[0].name = Some("Codec".into());
        assert_eq!(open_tab(&s, &json!({"tab": "codec"})).unwrap().1, "Codec");
        s.get_mut(a).unwrap().state = State::Closed;
        assert!(ws(&s, json!(a), None).unwrap_err().contains("closed"));
        assert!(open_tab(&s, &json!({"tab": "codec"})).is_err(), "a closed workspace's tab");
    }

    #[test]
    fn workspace_values() {
        let v = |args| overrides(&args, Profile::Standard);
        assert_eq!(v(json!({"profile": "Heavy"})), Ok((Some(Profile::Heavy), None, None)));
        assert_eq!(v(json!({"auto_continue": "follow", "sound": "muted"})), Ok((None, Some(None), Some(Sound::Muted))));
        assert_eq!(v(json!({"auto_continue": false})), Ok((None, Some(Some(false)), None)));
        assert_eq!(v(json!({"profile": "tasking", "sound": "always"})).unwrap().2, Some(Sound::Always));
        for wrong in
            [json!({"sound": "always"}), json!({"profile": "fast"}), json!({"profile": ""}), json!({"auto_continue": []}), json!({})]
        {
            assert!(v(wrong.clone()).is_err(), "{wrong}");
        }
        assert!(only(&json!({"workspace": 1, "permission_mode": "auto"}), &["workspace"]).unwrap_err().contains("permission_mode"));
    }
}
