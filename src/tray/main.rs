mod model;
mod theme;
use maprisma_applet::*;
use maprisma_kit_tray::{Event, Kind, Look, MenuItem, Status, Tray};
use tokio::sync::mpsc;

type Pixmaps = maprisma_kit_tray::Pixmaps;
mod icon;
struct State {
    colors: icon::Colors,
    running: Option<Running>,
    pending: Option<(Pending, std::time::Instant)>,
    menu: model::Item,
    error: Option<String>,
}
/// What a poll reads from disk (/proc, the pacman database, the test folder on /mnt/Data).
#[derive(Clone, Default)]
struct Probe {
    running: Option<Running>,
    version: String,
    has_notes: bool,
    has_start: bool,
}
/// Walk all of /proc and read the test folder every this many polls (a second window, a
/// new run's notes); while Maprisma isn't running every poll walks /proc, so a start shows
/// within one poll.
const FULL_SCAN_EVERY: u32 = 5;
/// What the last probe found, so an idle poll reads as little as possible.
struct ProbeMemory {
    polls: u32,
    running: Option<Running>,
    /// The pacman database folder's stamp (it changes when a package is added or removed)
    /// and the version read then: the folder has well over a thousand entries.
    version: Option<(theme::Stamp, String)>,
    /// has_notes / has_start of the test folder, read again on full polls, after an action and
    /// whenever Maprisma starts, stops or a recording begins or ends.
    test_folder: Option<(bool, bool)>,
}
static MEMORY: std::sync::Mutex<ProbeMemory> =
    std::sync::Mutex::new(ProbeMemory { polls: 0, running: None, version: None, test_folder: None });
/// The cached version still holds: the database folder's stamp is the same (a missing folder
/// stays missing) and the package entry it was read from is still there.
fn version_holds(seen: &theme::Stamp, now: &theme::Stamp, version: &str, entry_exists: impl Fn(&str) -> bool) -> bool {
    seen == now && (version.is_empty() || entry_exists(version))
}
/// The test folder must be read again: a full poll, or Maprisma started, stopped or began or
/// ended a recording (a session's notes are written while it runs).
fn test_folder_stale(full: bool, before: &Option<Running>, now: &Option<Running>) -> bool {
    full || before.is_some() != now.is_some()
        || before.as_ref().and_then(|r| r.recording.as_ref()) != now.as_ref().and_then(|r| r.recording.as_ref())
}
/// [fresh]: after a menu action everything is read again at once.
fn probe(fresh: bool) -> Probe {
    let mut memory = MEMORY.lock().unwrap_or_else(|e| e.into_inner());
    let full = fresh || memory.polls % FULL_SCAN_EVERY == 0;
    memory.polls = memory.polls.wrapping_add(1);
    let running = rescan(&memory.running, full);
    let reread_tests = test_folder_stale(full, &memory.running, &running);
    memory.running = running.clone();
    let stamp = theme::stamp(std::path::Path::new(PACMAN_DB));
    let entry = |v: &str| std::path::Path::new(PACMAN_DB).join(format!("maprisma-bin-{v}")).is_dir();
    let version = match &memory.version {
        Some((seen, version)) if !fresh && version_holds(seen, &stamp, version, entry) => version.clone(),
        _ => {
            let version = version();
            memory.version = Some((stamp, version.clone()));
            version
        }
    };
    let (has_notes, has_start) = match memory.test_folder {
        Some(known) if !reread_tests => known,
        _ => {
            let read = (last_run().is_some(), test_dir().join("start.sh").is_file());
            memory.test_folder = Some(read);
            read
        }
    };
    Probe { running, version, has_notes, has_start }
}
/// Runs blocking file-system work off the single runtime thread, so a slow or sleeping
/// disk never stalls D-Bus replies or the watcher registration.
async fn off_runtime<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(work).await.ok()
}
impl State {
    fn menu_for(&self, probe: &Probe) -> model::Item {
        model::menu(
            &self.running,
            self.pending.map(|p| p.0),
            &probe.version,
            probe.has_notes,
            probe.has_start,
        )
    }
    fn refresh(&mut self, probe: &Probe) {
        self.running = probe.running.clone();
        settle_pending(&self.running, &mut self.pending);
        self.menu = self.menu_for(probe);
        self.append_error();
    }
    fn append_error(&mut self) {
        self.menu.children.retain(|item| item.id != 21);
        if let Some(error) = &self.error {
            self.menu.children.push(model::Item {
                id: 21, label: error.clone(), enabled: false, separator: false,
                children: vec![], action: None,
            });
        }
    }
    fn status(&self) -> &'static str {
        model::status(&self.running)
    }
    fn tooltip(&self) -> String {
        status_text(&self.running, self.pending.map(|p| p.0))
    }
}
const BUS_NAME: &str = "com.maprisma.Control.Tray";
/// The drawn icons for the colours and running state they were drawn for: drawn again only
/// when either changes (the poll runs every 2 s).
#[derive(Default)]
struct Icons {
    key: Option<(icon::Colors, bool)>,
    icon: Pixmaps,
    attention: Pixmaps,
}
impl Icons {
    fn get(&mut self, colors: icon::Colors, running: bool) -> (Pixmaps, Pixmaps) {
        if self.key != Some((colors, running)) {
            self.icon = icon::pixmaps(colors, running);
            self.attention = icon::pixmaps(colors, true);
            self.key = Some((colors, running));
        }
        (self.icon.clone(), self.attention.clone())
    }
}
/// The app's menu (with its actions) as the shared tray shows it.
fn menu_of(item: &model::Item) -> MenuItem {
    MenuItem::item(item.id, item.label.clone())
        .enabled(item.enabled)
        .kind(if item.separator { Kind::Separator } else { Kind::Normal })
        .children(item.children.iter().map(menu_of).collect())
}
fn status_of(status: &str) -> Status {
    match status {
        "NeedsAttention" => Status::NeedsAttention,
        "Passive" => Status::Passive,
        _ => Status::Active,
    }
}
/// Everything the tray shows. IconName is empty so hosts use the drawn pixmaps (also in the
/// tooltip); the attention icon is the drawn running icon.
fn look(s: &State, icons: &mut Icons) -> Look {
    let (icon, attention) = icons.get(s.colors, s.running.is_some());
    Look {
        id: "maprisma-control".into(),
        title: tr("Maprisma Control"),
        status: status_of(s.status()),
        icon_pixmap: icon.clone(),
        attention_icon_pixmap: attention,
        tooltip_pixmap: icon,
        tooltip_title: tr("Maprisma Control"),
        tooltip_body: s.tooltip(),
        menu: menu_of(&s.menu),
        ..Default::default()
    }
}
/// What a tray event does: left click is Activate, middle click starts or stops Maprisma, a
/// menu entry runs its action in the menu shown now (with the error line).
fn action_of(event: Event, menu: &model::Item) -> Option<Action> {
    match event {
        Event::Activate { .. } => Some(Action::Activate),
        Event::SecondaryActivate { .. } => Some(Action::StartOrStop),
        Event::Menu(id) => menu.activate(id),
        _ => None, // scroll, menu opened/closed: nothing (as before)
    }
}
type PendingState = Option<(Pending, std::time::Instant)>;
/// Runs a menu action. Its blocking parts (starting, stopping, the test folder, saving the
/// language) run off the runtime thread, so the tray keeps answering D-Bus meanwhile.
async fn apply_action<F>(state: &mut State, action: Action, run: F)
where
    F: FnOnce(Action, Option<Running>, PendingState) -> PendingState + Send + 'static,
{
    if let Action::Language(index) = action {
        let error = off_runtime(move || i18n::set_language(index).err().map(|e| e.to_string()))
            .await
            .flatten();
        state.error = error.map(|error| trf("Could not save language: {0}", &[&error]));
        return;
    }
    let (running, pending) = (state.running.clone(), state.pending);
    state.pending = off_runtime(move || run(action, running, pending)).await.unwrap_or(pending);
}
async fn publish(
    tray: &Tray,
    state: &mut State,
    icons: &mut Icons,
    action: Option<Action>,
    read_colors: bool,
) -> zbus::Result<()> {
    // The desktop's colours (palette files, maybe a portal call) are read only when asked.
    let colors = if read_colors { Some(icon::colors(tray.connection()).await) } else { None };
    let fresh = action.is_some();
    let probe = off_runtime(move || probe(fresh)).await.unwrap_or_default();
    if let Some(colors) = colors {
        state.colors = colors;
    }
    state.refresh(&probe);
    if let Some(action) = action {
        apply_action(state, action, |action, running, mut pending| {
            execute(action, &running, &mut pending);
            pending
        })
        .await;
        state.menu = state.menu_for(&probe);
    }
    state.append_error();
    let new = look(state, icons);
    // Only what changed is signalled (menu, tooltip, icon, status, title).
    tray.update(|l| *l = new).await
}
/// Without the portal signal: polls between two reads of the desktop's colours (5 × 2 s).
const COLORS_EVERY: u32 = 5;
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut initial = State {
        colors: icon::choose(None, None),
        running: None,
        pending: None,
        menu: model::menu(&None, None, "", false, false),
        error: None,
    };
    initial.refresh(&off_runtime(|| probe(true)).await.unwrap_or_default());
    let mut icons = Icons::default();
    let first = look(&initial, &mut icons);
    let mut state = initial;
    // One tray per session: a second one ends here.
    let Some((tray, mut events)) = maprisma_kit_tray::start(BUS_NAME, first).await? else {
        return Ok(());
    };
    let mut poll = tokio::time::interval(POLL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Process scan every POLL. The icon colours are read again only when the theme files'
    // stamps change (a stat each poll) or the portal signals an appearance change; without
    // that signal, also every COLORS_EVERY polls as before.
    let mut theme = theme::ThemeWatch::new(theme::theme_paths(maprisma_kit::look::desktop()));
    let (portal_tx, mut portal_rx) = mpsc::channel(4);
    let portal_signal = theme::portal_changes(tray.connection().clone(), portal_tx).await;
    let mut polls = 0u32;
    loop {
        tokio::select! {
            _=poll.tick()=> {
                let read_colors = polls == 0
                    || theme.changed()
                    || (!portal_signal && polls % COLORS_EVERY == 0);
                publish(&tray, &mut state, &mut icons, None, read_colors).await?;
                polls = polls.wrapping_add(1);
            }
            Some(()) = portal_rx.recv() => {
                while portal_rx.try_recv().is_ok() {}
                publish(&tray, &mut state, &mut icons, None, true).await?;
            }
            Some(event) = events.recv() => {
                let action = action_of(event, &state.menu);
                if let Some(action) = action {
                    publish(&tray, &mut state, &mut icons, Some(action), true).await?;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cached_version_holds_until_the_database_or_its_entry_changes() {
        let a: theme::Stamp = Some((1, 4096, 10, 0));
        let b: theme::Stamp = Some((1, 4096, 11, 0));
        assert!(version_holds(&a, &a, "2.2-1", |_| true));
        assert!(!version_holds(&a, &b, "2.2-1", |_| true), "folder changed");
        // Same stamp, but the entry it came from is gone (an upgrade within one mtime tick).
        assert!(!version_holds(&a, &a, "2.2-1", |_| false));
        // Not installed: nothing to look for.
        assert!(version_holds(&a, &a, "", |_| panic!("looked up")));
        // No pacman database at all (not Arch): stays cached.
        assert!(version_holds(&None, &None, "", |_| false));
    }

    #[test]
    fn the_test_folder_is_read_again_when_a_session_starts_or_ends() {
        let run = |rec: Option<&str>| Some(Running { pids: vec![1], since: 0, recording: rec.map(Into::into) });
        assert!(!test_folder_stale(false, &run(None), &run(None)));
        assert!(test_folder_stale(true, &run(None), &run(None)));
        assert!(test_folder_stale(false, &run(None), &None), "stopped");
        assert!(test_folder_stale(false, &None, &run(None)), "started");
        assert!(test_folder_stale(false, &run(None), &run(Some("/r/a"))), "recording began");
        assert!(test_folder_stale(false, &run(Some("/r/a")), &run(None)), "recording ended");
        assert!(!test_folder_stale(false, &None, &None));
    }
    /// A slow action runs off the runtime thread: the tray's other work (D-Bus replies) goes on.
    #[tokio::test(flavor = "current_thread")]
    async fn a_slow_action_does_not_stall_the_tray() {
        let mut state = State {
            colors: icon::choose(None, None),
            running: None,
            pending: None,
            menu: model::menu(&None, None, "", false, true),
            error: None,
        };
        let start = std::time::Instant::now();
        let ((), other) = tokio::join!(
            apply_action(&mut state, Action::OpenFolder, |_, _, pending| {
                std::thread::sleep(std::time::Duration::from_millis(500));
                pending
            }),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                start.elapsed()
            }
        );
        assert!(other < std::time::Duration::from_millis(400), "the runtime was blocked by the action");
    }
    #[tokio::test(flavor = "current_thread")]
    async fn disk_work_runs_off_the_runtime_thread() {
        let runtime = std::thread::current().id();
        let worker = off_runtime(|| std::thread::current().id()).await.unwrap();
        assert_ne!(runtime, worker);
    }
    #[test]
    fn the_shared_menu_mirrors_the_apps() {
        let r = Some(Running { pids: vec![1], since: 0, recording: Some("/tmp/run".into()) });
        for ours in [model::menu(&None, None, "1.2", false, true), model::menu(&r, None, "", true, true)] {
            let shown = menu_of(&ours);
            fn same(a: &MenuItem, b: &model::Item) {
                assert_eq!((a.id, &a.label, a.enabled), (b.id, &b.label, b.enabled));
                assert_eq!(a.kind == Kind::Separator, b.separator);
                assert_eq!(a.children.len(), b.children.len());
                a.children.iter().zip(&b.children).for_each(|(a, b)| same(a, b));
            }
            same(&shown, &ours);
        }
        let ours = model::menu(&None, None, "", false, true);
        // Clicks map back to the app's actions; separators, info lines and unknown ids do nothing.
        assert_eq!(action_of(Event::Menu(8), &ours), Some(Action::Start));
        assert_eq!(action_of(Event::Menu(9), &ours), Some(Action::StartRecorded));
        assert_eq!(action_of(Event::Menu(13), &ours), Some(Action::OpenControl));
        assert_eq!(action_of(Event::Menu(5), &ours), None);
        assert_eq!(action_of(Event::Menu(-1), &ours), None);
        assert_eq!(action_of(Event::Activate { x: 0, y: 0 }, &ours), Some(Action::Activate));
        assert_eq!(action_of(Event::SecondaryActivate { x: 0, y: 0 }, &ours), Some(Action::StartOrStop));
        assert_eq!(action_of(Event::Scroll { delta: 1, orientation: "vertical".into() }, &ours), None);
        assert_eq!(action_of(Event::MenuOpened(0), &ours), None);
        assert_eq!(action_of(Event::MenuClosed(0), &ours), None);
        assert_eq!(action_of(Event::Menu(100), &ours), Some(Action::Language(0)));
        assert_eq!(action_of(Event::Menu(12), &ours), Some(Action::OpenFolder));
        // While Maprisma runs (recording): window, stop, notes, folder.
        let running = model::menu(&r, None, "", true, true);
        assert_eq!(action_of(Event::Menu(6), &running), Some(Action::ToggleWindow));
        assert_eq!(action_of(Event::Menu(7), &running), Some(Action::Stop));
        assert_eq!(action_of(Event::Menu(11), &running), Some(Action::OpenNotes));
        assert_eq!(action_of(Event::Menu(12), &running), Some(Action::OpenFolder));
        assert_eq!(action_of(Event::Menu(8), &running), None);
        assert!(menu_of(&running).find(6).unwrap().enabled);
        // Starting or stopping: window and stop are shown but do nothing.
        let busy = model::menu(&r, Some(Pending::Stopping), "", true, true);
        assert!(!menu_of(&busy).find(7).unwrap().enabled);
        assert_eq!(action_of(Event::Menu(6), &busy), None);
        assert_eq!(action_of(Event::Menu(7), &busy), None);
    }
    #[test]
    fn the_look_draws_the_icons_and_shows_the_error_line() {
        let mut s = State {
            colors: icon::choose(None, None),
            running: None,
            pending: None,
            menu: model::menu(&None, None, "", false, true),
            error: Some("Could not save language: x".into()),
        };
        s.append_error();
        let mut icons = Icons::default();
        let l = look(&s, &mut icons);
        assert_eq!((l.id.as_str(), l.icon_name.as_str(), l.attention_icon_name.as_str(), l.tooltip_icon.as_str()), ("maprisma-control", "", "", ""));
        assert_eq!(l.icon_pixmap, icon::pixmaps(s.colors, false));
        assert_eq!(l.attention_icon_pixmap, icon::pixmaps(s.colors, true));
        assert_eq!(l.tooltip_pixmap, l.icon_pixmap);
        assert_eq!((l.title.clone(), l.tooltip_title.clone(), l.tooltip_body.clone()), (tr("Maprisma Control"), tr("Maprisma Control"), s.tooltip()));
        assert_eq!(l.status, Status::Active);
        let error = l.menu.find(21).unwrap();
        assert!(!error.enabled);
        assert_eq!(action_of(Event::Menu(21), &s.menu), None);
        // Recording: needs attention, and the running icon is drawn (again only on a change).
        s.running = Some(Running { pids: vec![1], since: 0, recording: Some("/r".into()) });
        let l = look(&s, &mut icons);
        assert_eq!(l.status, Status::NeedsAttention);
        assert_eq!(l.icon_pixmap, icon::pixmaps(s.colors, true));
        assert_eq!(icons.key, Some((s.colors, true)));
    }
}
