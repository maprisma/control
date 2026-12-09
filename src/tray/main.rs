mod model;
mod watch;
mod theme;
use maprisma_applet::*;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{Mutex, mpsc};
use zbus::{
    Connection,
    object_server::SignalEmitter,
    zvariant::{OwnedObjectPath, OwnedValue, Value as Variant},
};

type Props = HashMap<String, OwnedValue>;
type Layout = (i32, Props, Vec<OwnedValue>);
type Pixmaps = Vec<(i32, i32, Vec<u8>)>;
mod icon;
struct State {
    colors: icon::Colors,
    running: Option<Running>,
    pending: Option<(Pending, std::time::Instant)>,
    menu: model::Item,
    revision: u32,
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
type Shared = Arc<Mutex<State>>;
#[derive(Clone)]
struct Menu {
    state: Shared,
    tx: mpsc::UnboundedSender<Action>,
}
fn owned<T: Into<Variant<'static>>>(value: T) -> OwnedValue {
    OwnedValue::try_from(value.into()).unwrap()
}
fn properties(item: &model::Item, names: &[String]) -> Props {
    let mut props = Props::new();
    props.insert("label".into(), owned(item.label.clone()));
    props.insert("enabled".into(), owned(item.enabled));
    props.insert("visible".into(), owned(true));
    if !item.children.is_empty() {
        props.insert("children-display".into(), owned("submenu"));
    }
    if item.separator {
        props.insert("type".into(), owned("separator"));
    }
    if !names.is_empty() {
        props.retain(|key, _| names.contains(key));
    }
    props
}
fn layout(item: &model::Item, depth: i32, names: &[String]) -> Layout {
    (
        item.id,
        properties(item, names),
        if depth == 0 {
            vec![]
        } else {
            item.children
                .iter()
                .map(|c| {
                    OwnedValue::try_from(Variant::new(layout(
                        c,
                        if depth < 0 { -1 } else { depth - 1 },
                        names,
                    )))
                    .unwrap()
                })
                .collect()
        },
    )
}
impl Menu {
    async fn dispatch(&self, id: i32, event: &str) -> bool {
        let s = self.state.lock().await;
        let menu = s.menu.clone();
        let Some(item) = menu.find(id) else {
            return false;
        };
        if event == "clicked" {
            if let Some(action) = menu.activate(item.id) {
                let _ = self.tx.send(action);
            }
        }
        true
    }
}
#[zbus::interface(name = "com.canonical.dbusmenu")]
impl Menu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }
    #[zbus(property)]
    fn text_direction(&self) -> &str {
        "ltr"
    }
    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }
    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        vec![]
    }
    async fn get_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        property_names: Vec<String>,
    ) -> zbus::fdo::Result<(u32, Layout)> {
        let s = self.state.lock().await;
        let menu = s.menu.clone();
        let item = menu
            .find(parent_id)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs(tr("Unknown menu ID")))?;
        Ok((s.revision, layout(item, recursion_depth, &property_names)))
    }
    async fn get_group_properties(
        &self,
        ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> Vec<(i32, Props)> {
        let s = self.state.lock().await;
        let menu = s.menu.clone();
        ids.iter()
            .filter_map(|id| {
                menu.find(*id)
                    .map(|i| (*id, properties(i, &property_names)))
            })
            .collect()
    }
    async fn get_property(&self, id: i32, name: String) -> zbus::fdo::Result<OwnedValue> {
        let s = self.state.lock().await;
        let menu = s.menu.clone();
        menu.find(id)
            .and_then(|i| properties(i, &[]).remove(&name))
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs(tr("Unknown menu property")))
    }
    async fn event(&self, id: i32, event_id: String, _data: OwnedValue, _timestamp: u32) {
        self.dispatch(id, &event_id).await;
    }
    async fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        let mut errors = vec![];
        for (id, event, _, _) in events {
            if !self.dispatch(id, &event).await {
                errors.push(id);
            }
        }
        errors
    }
    async fn about_to_show(&self, _id: i32) -> bool {
        false
    }
    async fn about_to_show_group(&self, ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        let s = self.state.lock().await;
        let menu = s.menu.clone();
        (
            vec![],
            ids.into_iter()
                .filter(|id| menu.find(*id).is_none())
                .collect(),
        )
    }
    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;
}
struct Tray {
    state: Shared,
    tx: mpsc::UnboundedSender<Action>,
}
#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Tray {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }
    #[zbus(property)]
    fn id(&self) -> &str {
        "maprisma-control"
    }
    #[zbus(property)]
    fn title(&self) -> String {
        tr("Maprisma Control")
    }
    #[zbus(property)]
    async fn status(&self) -> &str {
        self.state.lock().await.status()
    }
    #[zbus(property)]
    fn window_id(&self) -> u32 {
        0
    }
    #[zbus(property)]
    async fn icon_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    async fn icon_pixmap(&self) -> Pixmaps {
        let s = self.state.lock().await;
        icon::pixmaps(s.colors, s.running.is_some())
    }
    #[zbus(property)]
    fn overlay_icon_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    fn overlay_icon_pixmap(&self) -> Pixmaps {
        vec![]
    }
    #[zbus(property)]
    fn attention_icon_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    async fn attention_icon_pixmap(&self) -> Pixmaps {
        icon::pixmaps(self.state.lock().await.colors, true)
    }
    #[zbus(property)]
    fn attention_movie_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    async fn tool_tip(&self) -> (String, Pixmaps, String, String) {
        (
            String::new(),
            self.icon_pixmap().await,
            tr("Maprisma Control"),
            self.state.lock().await.tooltip(),
        )
    }
    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn menu(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from("/MenuBar").unwrap()
    }
    fn activate(&self, _x: i32, _y: i32) {
        let _ = self.tx.send(Action::Activate);
    }
    fn secondary_activate(&self, _x: i32, _y: i32) {
        let _ = self.tx.send(Action::StartOrStop);
    }
    fn context_menu(&self, _x: i32, _y: i32) {} // The host displays the exported Menu.
    fn scroll(&self, _delta: i32, _orientation: String) {}
    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}
type PendingState = Option<(Pending, std::time::Instant)>;
/// Runs a menu action. Its blocking parts (starting, stopping, the test folder, saving the
/// language) run off the runtime thread.
async fn apply_action<F>(state: &Shared, action: Action, run: F)
where
    F: FnOnce(Action, Option<Running>, PendingState) -> PendingState + Send + 'static,
{
    if let Action::Language(index) = action {
        let error = off_runtime(move || i18n::set_language(index).err().map(|e| e.to_string()))
            .await
            .flatten();
        state.lock().await.error = error.map(|error| trf("Could not save language: {0}", &[&error]));
        return;
    }
    // The state lock is not held while the action runs: D-Bus handlers keep answering.
    let (running, pending) = {
        let s = state.lock().await;
        (s.running.clone(), s.pending)
    };
    let pending = off_runtime(move || run(action, running, pending)).await.unwrap_or(pending);
    state.lock().await.pending = pending;
}
async fn publish(
    connection: &Connection,
    state: &Shared,
    action: Option<Action>,
    read_colors: bool,
) -> zbus::Result<()> {
    // The desktop's colours (palette files, maybe a portal call) are read only when asked.
    let colors = if read_colors { Some(icon::colors(connection).await) } else { None };
    let fresh = action.is_some();
    let probe = off_runtime(move || probe(fresh)).await.unwrap_or_default();
    let mut s = state.lock().await;
    let before = s.menu.clone();
    let old_status = s.status();
    let old_tooltip = s.tooltip();
    let old_icon = (s.running.is_some(), s.colors);
    if let Some(colors) = colors {
        s.colors = colors;
    }
    s.refresh(&probe);
    drop(s);
    if let Some(action) = action {
        apply_action(state, action, |action, running, mut pending| {
            execute(action, &running, &mut pending);
            pending
        })
        .await;
    }
    let mut s = state.lock().await;
    if action.is_some() {
        s.menu = s.menu_for(&probe);
    }
    s.append_error();
    let changed = before != s.menu;
    if changed {
        s.revision = s.revision.wrapping_add(1);
    }
    let revision = s.revision;
    let status = s.status();
    let tooltip_changed = old_tooltip != s.tooltip();
    let icon_changed = old_icon != (s.running.is_some(), s.colors);
    drop(s);
    if changed {
        Menu::layout_updated(&SignalEmitter::new(connection, "/MenuBar")?, revision, 0).await?;
    }
    if tooltip_changed {
        Tray::new_tool_tip(&SignalEmitter::new(connection, "/StatusNotifierItem")?).await?;
    }
    if icon_changed {
        Tray::new_icon(&SignalEmitter::new(connection, "/StatusNotifierItem")?).await?;
    }
    if status != old_status {
        Tray::new_status(
            &SignalEmitter::new(connection, "/StatusNotifierItem")?,
            status,
        )
        .await?;
    }
    Ok(())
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
        revision: 1,
        error: None,
    };
    initial.refresh(&off_runtime(|| probe(true)).await.unwrap_or_default());
    let state = Arc::new(Mutex::new(initial));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let connection = zbus::connection::Builder::session()?
        .serve_at(
            "/StatusNotifierItem",
            Tray {
                state: state.clone(),
                tx: tx.clone(),
            },
        )?
        .serve_at(
            "/MenuBar",
            Menu {
                state: state.clone(),
                tx,
            },
        )?
        .build()
        .await?;
    // One tray per session: a second one ends here (zbus would otherwise
    // queue the name request and keep running).
    if connection.request_name_with_flags("com.maprisma.Control.Tray", zbus::fdo::RequestNameFlags::DoNotQueue.into()).await.is_err() {
        return Ok(());
    }
    // Registers now and again whenever a StatusNotifierWatcher appears (Plasma starting after
    // us, panel or shell restarts), driven by NameOwnerChanged instead of polling.
    tokio::spawn(watch::keep_registered(connection.clone(), "com.maprisma.Control.Tray"));
    let mut poll = tokio::time::interval(POLL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Process scan every POLL. The icon colours are read again only when the theme files'
    // stamps change (a stat each poll) or the portal signals an appearance change; without
    // that signal, also every COLORS_EVERY polls as before.
    let mut theme = theme::ThemeWatch::new(theme::theme_paths(maprisma_kit::look::desktop()));
    let (portal_tx, mut portal_rx) = mpsc::channel(4);
    let portal_signal = theme::portal_changes(connection.clone(), portal_tx).await;
    let mut polls = 0u32;
    loop {
        tokio::select! {
            _=poll.tick()=> {
                let read_colors = polls == 0
                    || theme.changed()
                    || (!portal_signal && polls % COLORS_EVERY == 0);
                publish(&connection, &state, None, read_colors).await?;
                polls = polls.wrapping_add(1);
            }
            Some(()) = portal_rx.recv() => {
                while portal_rx.try_recv().is_ok() {}
                publish(&connection, &state, None, true).await?;
            }
            Some(action)=rx.recv()=> { publish(&connection, &state, Some(action), true).await?; }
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
    /// D-Bus handlers lock the state: a slow action must not hold that lock meanwhile.
    #[tokio::test(flavor = "current_thread")]
    async fn a_slow_action_does_not_hold_the_state() {
        let state = Arc::new(Mutex::new(State {
            colors: icon::choose(None, None),
            running: None,
            pending: None,
            menu: model::menu(&None, None, "", false, true),
            revision: 1,
            error: None,
        }));
        let action = tokio::spawn({
            let state = state.clone();
            async move {
                apply_action(&state, Action::OpenFolder, |_, _, pending| {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    pending
                })
                .await;
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let free = tokio::time::timeout(std::time::Duration::from_millis(100), state.lock()).await.is_ok();
        action.await.unwrap();
        assert!(free, "the state stayed locked during the action");
    }
    #[tokio::test(flavor = "current_thread")]
    async fn disk_work_runs_off_the_runtime_thread() {
        let runtime = std::thread::current().id();
        let worker = off_runtime(|| std::thread::current().id()).await.unwrap();
        assert_ne!(runtime, worker);
    }
    #[test]
    fn dbus_layout_signature_depth_and_properties() {
        let menu = model::menu(&None, None, "", false, true);
        assert_eq!(
            Variant::new(layout(&menu, -1, &[]))
                .value_signature()
                .to_string(),
            "(ia{sv}av)"
        );
        assert!(layout(&menu, 0, &[]).2.is_empty());
        assert_eq!(layout(&menu, 1, &[]).2.len(), menu.children.len());
        let props = properties(menu.find(5).unwrap(), &["type".into()]);
        assert_eq!(props.len(), 1);
        assert_eq!(<&str>::try_from(&props["type"]).unwrap(), "separator");
    }
    #[tokio::test]
    async fn events_and_groups_without_bus() {
        let state = Arc::new(Mutex::new(State {
            colors: icon::choose(None, None),
            running: None,
            pending: None,
            menu: model::menu(&None, None, "", false, true),
            revision: 1,
            error: None,
        }));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let menu = Menu {
            state: state.clone(),
            tx: tx.clone(),
        };
        menu.event(8, "clicked".into(), owned(0i32), 0).await;
        assert_eq!(rx.try_recv().unwrap(), Action::Start);
        assert_eq!(
            menu.event_group(vec![
                (9, "clicked".into(), owned(0i32), 0),
                (-1, "clicked".into(), owned(0i32), 0),
                (11, "clicked".into(), owned(0i32), 0)
            ])
            .await,
            vec![-1]
        );
        assert_eq!(rx.try_recv().unwrap(), Action::StartRecorded);
        assert!(rx.try_recv().is_err());
        menu.event(8, "hovered".into(), owned(0i32), 0).await;
        assert!(rx.try_recv().is_err());
        let tray = Tray { state, tx };
        tray.activate(0, 0);
        tray.secondary_activate(0, 0);
        assert_eq!(rx.try_recv().unwrap(), Action::Activate);
        assert_eq!(rx.try_recv().unwrap(), Action::StartOrStop);
    }
}
