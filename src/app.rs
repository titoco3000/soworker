//! Application state and per-frame logic: input, walking, click-to-move, zones, presence.
//! Pure logic (no window, no sockets) so it runs the same in the window and in tests.
use crate::calls::{MediaCmd, MediaEvent};
use crate::meeting::{Ctl, Dock, Hit, TileBtn};
use crate::proto::{ClusterInfo, Cmd, Net, User};
use crate::world::{tile, World, T};
use std::collections::HashMap;

pub const SPEED: f32 = 800.0; // world units / second, same as the official client
const TICK: f64 = 0.205; // official client sends `move` about every 205 ms while walking

#[derive(Clone, Debug, Default)]
pub struct Avatar {
    pub id: String,
    pub name: String,
    pub x: f32,
    pub y: f32,
    pub tx: f32,
    pub ty: f32,
    pub state: String,
    pub speaking: bool,
    pub photo: Option<String>,
    pub portrait: Option<String>,
    pub status: String,
    pub mode: String,
    pub zone: Option<String>,
}

impl Avatar {
    /// Away = out of calls (`none-away`) or set to busy.
    pub fn away(&self) -> bool {
        self.mode == "none-away" || self.status == "busy"
    }
}

/// Someone who waved at us and has not been answered yet.
#[derive(Clone, Debug)]
pub struct WaveIn {
    pub from: String,
    pub name: String,
    pub at: f64,
}

/// A picture in RGBA, as it arrives from the loaders (avatars are premultiplied, video is opaque).
pub struct Frame {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

pub struct Tile {
    pub key: String,
    pub name: String,
    pub img: Frame,
}

/// Call state shown in the UI. `want` is the LiveKit room the server asked us to be in.
#[derive(Default)]
pub struct CallUi {
    pub want: Option<String>,
    pub joined: Option<String>,
    pub mic: bool,
    pub cam: bool,
    pub share: bool,
    pub peer_muted: std::collections::HashSet<String>,
    /// Who is in the LiveKit room right now (None until the room reports); the tiles follow this, not the gaia roster.
    pub peers: Option<Vec<(String, String)>>,
    /// A call we left on purpose: ignore further tokens for this room until the server moves us elsewhere
    /// or we walk into a meeting area again.
    pub ignore_room: Option<String>,
    pub tiles: Vec<Tile>,
    pub speakers: std::collections::HashSet<String>,
    /// When we raised our hand (Unix ms), while it is up; and who else in the call has theirs up, with when we first
    /// saw each one go up (Unix ms, our own clock, so the order is the order we noticed them in).
    pub hand: Option<i64>,
    pub hands: HashMap<String, i64>,
    /// Since when LiveKit has listed us as speaking without a break: a second of it lowers our hand.
    pub talking_since: Option<f64>,
    /// Since when we record the call, while we do; and the elapsed seconds last drawn (the clock repaints once a second).
    pub recording: Option<std::time::Instant>,
    pub rec_shown: u64,
    /// The call dropped without us asking (network, LiveKit ended it, the join failed) while the server still has us in
    /// that meeting: when to try again (`now` seconds), and how many tries in a row so far (for the back-off).
    pub rejoin_at: Option<f64>,
    pub drops: u32,
    /// Someone else was in this LiveKit room at some point, and since when nobody is (they all left): gaia may keep a
    /// meeting with only us in it, so after `ALONE_GRACE` seconds we leave the call ourselves.
    pub had_peers: bool,
    pub alone_since: Option<f64>,
    /// `ignore_room` is set because everyone else left (not because we walked out): a gaia event that shows others in
    /// the meeting again, or no meeting, lifts it.
    pub left_alone: bool,
}

/// How long we stay in a call after the last other person left it.
const ALONE_GRACE: f64 = 20.0;

/// How far apart two avatars stand when we walk up to someone: they are drawn 80 units wide, and a walk may end up to 12
/// units short of its goal.
const APART: f32 = 110.0;

/// What waits for the user's yes in the "leave the meeting?" dialog.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LeaveAsk {
    /// A walk out of the meeting area: the click target and whether it was a teleport (None: with the keys).
    WalkOut(Option<(f32, f32, bool)>),
    /// Esc: the same as the leave button.
    ToDesk,
}

impl LeaveAsk {
    /// The dialog's text.
    pub fn lines(self) -> [&'static str; 2] {
        match self {
            LeaveAsk::WalkOut(_) => ["You are in a call in this area.", "Walking out of it leaves the call."],
            LeaveAsk::ToDesk => ["This leaves the call and walks you to your desk,", "or to a free spot near it if someone is there."],
        }
    }
}

/// What the system draws over the window's edges (window pixels): status bar, navigation bar, display cutout, and the
/// soft keyboard (`ime`, from the bottom). Zero on the desktop.
#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct Insets {
    pub top: f32,
    pub bottom: f32,
    pub left: f32,
    pub right: f32,
    pub ime: f32,
}

#[derive(Default, Clone, Copy)]
pub struct Keys {
    pub up: bool,
    pub down: bool,
    pub left: bool,
    pub right: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LoginPhase {
    Idle,
    Waiting,
    Failed(String),
    /// The saved sign-in could not be checked because there is no connection; retrying may well work.
    Offline,
    /// The camera looks for the desktop's sign-in code (Android).
    Scanning,
}

impl LoginPhase {
    /// The screen for a sign-in that ended with `err`.
    pub fn after_error(err: String) -> Self {
        if err.contains("cancelled") {
            LoginPhase::Idle
        } else if crate::session::is_offline(&err) {
            LoginPhase::Offline
        } else {
            LoginPhase::Failed(err)
        }
    }

    /// The screen when loading the saved sign-in at start-up failed with `err`.
    pub fn after_load_error(session_exists: bool, err: String) -> Self {
        if !session_exists {
            LoginPhase::Idle
        } else if crate::session::is_offline(&err) {
            LoginPhase::Offline
        } else {
            LoginPhase::Failed(format!("Your saved sign-in no longer works ({err})."))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LoginAct {
    Start,
    Cancel,
    /// Check the saved sign-in again (after it could not be checked offline).
    Retry,
    /// Read the sign-in code shown by the desktop app with the camera (Android).
    Scan,
}

#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub struct State {
    pub world: World,
    pub me_id: String,
    pub room: String,
    pub spawn: Option<(f32, f32)>,
    /// The room's desks by id, the room's definition id, and who owns which desk (None until Firestore answers).
    pub desks: HashMap<String, (f32, f32)>,
    pub room_def: String,
    pub desk_owners: Option<Vec<crate::desks::Desk>>,
    pub users: HashMap<String, Avatar>,
    /// The office's member list (online and offline) and what the sidebar is showing.
    pub roster: Vec<crate::roster::Member>,
    pub sidebar: crate::directory::Ui,
    pub waves: Vec<WaveIn>,
    pub chat: crate::chatstate::Chat,
    pub chat_out: Vec<crate::chat::ChatCmd>,
    /// UI sounds to play; the window drains this.
    pub sounds: Vec<crate::sound::Sound>,
    /// Window focus, the push-to-talk key's name, whether we opened the mic for a held key, and a pending "Press F1 to talk" notification.
    pub focused: bool,
    pub talk_key: String,
    talk_held: bool,
    last_hint: f64,
    pub hint_out: bool,
    pub cluster: Option<ClusterInfo>,
    pub scale: f32,
    pub keys: Keys,
    pub path: Option<Vec<(f32, f32)>>,
    pub path_goal: (f32, f32),
    pub available: bool,
    pub dry: bool,
    pub status: String,
    pub toast: Option<(String, f64)>,
    /// The latest recording's transcript and when that news came: on screen while it is made, a little while once
    /// saved, and a failure until dismissed.
    pub transcript: Option<(crate::transcribe::Status, f64)>,
    pub outbox: Vec<Cmd>,
    pub media_out: Vec<MediaCmd>,
    /// Noise cancellation on the microphone (the `noiseCancellation` setting); the media thread is told at start.
    pub noise_cancel: bool,
    /// How hard noise cancellation works, 0..=1 (the `noiseStrength` setting).
    pub noise_strength: f32,
    /// Low-data mode as the user set it (the `lowDataMode` setting): no camera sent, none received.
    pub low_data_user: bool,
    /// The window is on screen (Android: between `resumed` and `suspended`). Not visible forces low-data mode.
    pub visible: bool,
    /// The screen is locked (Android reports it), for the message only.
    pub locked: bool,
    /// Our camera was on when low-data mode turned it off: say it stayed off once the mode ends.
    cam_paused: bool,
    /// The video policy the media thread was last told.
    policy_sent: crate::calls::VideoPolicy,
    pub call: CallUi,
    pub dock: Dock,
    /// Circle-masked avatar pictures by user id, and what we already asked the loader for.
    pub pics: HashMap<String, Frame>,
    pub avatar_req: Vec<(String, String)>,
    avatar_asked: HashMap<String, String>,
    left_zone: Option<String>,
    pub dirty: bool,
    /// Something besides a video frame changed since the last draw (the window redraws the map layer, not just the video).
    pub scene: bool,
    /// Set when the user asked to move to the other client; the frontend hands over and closes.
    pub switch: Option<crate::mode::UiMode>,
    /// The profile panel (log out, devices), while it is open.
    pub profile: Option<crate::profile::Profile>,
    /// Logout flow: the confirmation dialog, then the request the window acts on.
    pub confirm_logout: bool,
    /// The phone sign-in code on screen (desktop window client): its text and until when it shows (Unix seconds).
    pub pair_code: Option<(String, f64)>,
    /// "Sign in a phone" was pressed: the window client makes the code from the saved session.
    pub pair_wanted: bool,
    /// Asked to confirm walking out of the meeting area while in a call; holds where a click was heading (None = arrow keys).
    pub confirm_leave: Option<LeaveAsk>,
    pub logout_requested: bool,
    /// Some = show the sign-in screen instead of the world; `login_act` is what the user just asked for.
    pub login: Option<LoginPhase>,
    pub login_act: Option<LoginAct>,
    /// Diagnostics: how many zone changes we sent and cluster events we got.
    pub zone_sent: u32,
    pub clusters_seen: u32,
    /// Display scale factor (HiDPI): multiplies zoom and UI text sizes.
    pub ui: f32,
    /// The system bars and the soft keyboard over the window (Android).
    pub insets: Insets,
    moving: bool,
    last_send: f64,
    stuck: f32,
    /// At start-up we walk to our desk once everything needed for it has arrived (see `walk_to_desk_at_start`): whether
    /// that is still to do, how many routes were tried, and the map's size with when it last changed.
    desk_at_start: bool,
    /// Benchmark mode: the scenario this run plays by itself (see `bench.rs`).
    bench: Option<crate::bench::Plan>,
    desk_tries: u8,
    desk_map: (usize, f64),
    cur_zone: Option<Option<String>>, // None = not reported yet
    pub cur_zone_id: Option<String>,
}

impl State {
    pub fn new(me_id: &str, dry: bool) -> Self {
        // a benchmark measures the plain microphone (SoWork's page has no noise cancellation by default); not saved
        let noise_cancel = crate::calls::noise_cancel_setting() && std::env::var_os("SOWORKER_BENCH").is_none();
        let noise_strength = crate::calls::noise_strength_setting();
        crate::calls::set_noise_strength(noise_strength);
        let low_data_user = crate::calls::low_data_setting();
        let policy = Self::policy_for(low_data_user, true);
        State {
            world: World::default(),
            me_id: me_id.into(),
            room: String::new(),
            spawn: None,
            desks: HashMap::new(),
            room_def: String::new(),
            desk_owners: None,
            users: HashMap::new(),
            roster: vec![],
            sidebar: crate::directory::Ui {
                collapsed: crate::calls::setting("sidebarCollapsed").as_bool().unwrap_or(false),
                split: crate::calls::setting("sidebarSplit").as_f64().unwrap_or(0.0) as f32,
                ..Default::default()
            },
            waves: vec![],
            chat: Default::default(),
            chat_out: vec![],
            sounds: vec![],
            focused: true,
            talk_key: crate::talk::DEFAULT_KEY.into(),
            talk_held: false,
            last_hint: -1e9,
            hint_out: false,
            cluster: None,
            scale: 0.35,
            keys: Keys::default(),
            path: None,
            path_goal: (0.0, 0.0),
            available: true,
            dry,
            status: "connecting…".into(),
            toast: None,
            transcript: None,
            outbox: vec![],
            media_out: vec![MediaCmd::NoiseCancel(noise_cancel), MediaCmd::VideoPolicy(policy)],
            noise_cancel,
            noise_strength,
            low_data_user,
            visible: true,
            locked: false,
            cam_paused: false,
            policy_sent: policy,
            call: CallUi::default(),
            dock: Dock::default(),
            pics: HashMap::new(),
            avatar_req: vec![],
            avatar_asked: HashMap::new(),
            left_zone: None,
            dirty: true,
            scene: true,
            switch: None,
            profile: None,
            confirm_logout: false,
            pair_code: None,
            pair_wanted: false,
            confirm_leave: None,
            logout_requested: false,
            login: None,
            login_act: None,
            zone_sent: 0,
            clusters_seen: 0,
            ui: 1.0,
            insets: Insets::default(),
            moving: false,
            last_send: 0.0,
            stuck: 0.0,
            desk_at_start: true, // a benchmark too: each run starts from the desk, not where the last one left us
            bench: crate::bench::Plan::from_env(),
            desk_tries: 0,
            desk_map: (0, 0.0),
            cur_zone: None,
            cur_zone_id: None,
        }
    }

    pub fn me(&self) -> Option<&Avatar> {
        self.users.get(&self.me_id)
    }

    fn avatar(u: User) -> Avatar {
        Avatar { tx: u.x, ty: u.y, id: u.id, name: u.name, x: u.x, y: u.y, state: u.state, speaking: false, photo: u.photo, portrait: u.portrait, status: u.status, mode: u.mode, zone: u.zone }
    }

    /// Ask the loader for a user's picture when we know where it is and have not asked for that URL yet.
    #[cfg(not(feature = "gui"))]
    fn want_avatar(&mut self, _id: &str) {}

    #[cfg(feature = "gui")]
    fn want_avatar(&mut self, id: &str) {
        use crate::avatars;
        let Some(u) = self.users.get(id) else { return };
        let Some(url) = avatars::source_url(u.photo.as_deref(), u.portrait.as_deref()) else { return };
        if self.avatar_asked.get(id) != Some(&url) {
            self.avatar_asked.insert(id.to_string(), url.clone());
            self.avatar_req.push((id.to_string(), url));
        }
    }

    pub fn say(&mut self, msg: impl Into<String>, now: f64) {
        self.toast = Some((msg.into(), now + 4.0));
        self.dirty = true;
    }

    pub fn apply(&mut self, ev: Net, now: f64) {
        self.dirty = true;
        match ev {
            Net::Connected => self.status.clear(),
            Net::Disconnected => self.status = "reconnecting…".into(),
            Net::Replaced => {
                eprintln!("[{now:6.1}] net: replaced by another session of this account");
                self.status = "SoWork was opened somewhere else".into();
                self.say("SoWork was opened somewhere else: this one is disconnected", now);
                self.call.want = None; // on purpose: no rejoin
                self.call.rejoin_at = None;
                self.media_out.push(MediaCmd::Leave);
            }
            Net::Error(e) => {
                eprintln!("[{now:6.1}] net: {e}");
                self.say(e, now)
            }
            Net::Object(o) => self.world.apply(o),
            Net::Desks { definition, desks } => {
                self.room_def = definition;
                self.desks = desks.into_iter().map(|(id, x, y)| (id, (x, y))).collect();
            }
            Net::DeskOwners(d) => self.desk_owners = Some(d),
            Net::Room { name, spawn, users } => {
                self.room = name;
                self.spawn = spawn;
                let mine = self.users.get(&self.me_id).cloned();
                self.users = users.into_iter().map(|u| (u.id.clone(), Self::avatar(u))).collect();
                if let Some(m) = mine.filter(|_| !self.users.contains_key(&self.me_id)) {
                    self.users.insert(m.id.clone(), m);
                }
                self.cur_zone = None;
                self.world.rebuild_if_dirty();
                self.check_spawn();
                for id in self.users.keys().cloned().collect::<Vec<_>>() {
                    self.want_avatar(&id);
                }
            }
            Net::Move(id, x, y) if id != self.me_id => {
                if let Some(u) = self.users.get_mut(&id) {
                    u.tx = x;
                    u.ty = y;
                    if (u.tx - u.x).hypot(u.ty - u.y) > 1000.0 {
                        (u.x, u.y) = (x, y);
                    }
                }
            }
            Net::State(id, s) if id != self.me_id => {
                if let Some(u) = self.users.get_mut(&id) {
                    u.state = s;
                }
            }
            Net::Join(u) if u.id != self.me_id => {
                let id = u.id.clone();
                self.users.insert(id.clone(), Self::avatar(u));
                self.want_avatar(&id);
            }
            Net::UserInfo { id, name, photo, portrait } => {
                if let Some(u) = self.users.get_mut(&id) {
                    if let Some(n) = name { u.name = n; }
                    if let Some(p) = photo { u.photo = p; }
                    if portrait.is_some() { u.portrait = portrait; }
                }
                self.want_avatar(&id);
            }
            Net::PhotoCancelled => self.toast = None,
            Net::PhotoChanged { url, .. } => {
                if let Some(me) = self.users.get_mut(&self.me_id) {
                    me.photo = Some(url);
                }
                let me = self.me_id.clone();
                self.want_avatar(&me);
                self.say("Profile photo updated", now);
            }
            Net::Avatar { id, size, rgba } => {
                if rgba.len() == (size * size * 4) as usize {
                    self.pics.insert(id, Frame { w: size, h: size, rgba });
                }
            }
            Net::Leave(id) if id != self.me_id => {
                self.users.remove(&id);
            }
            Net::Speaking(id, on) if id != self.me_id => {
                if let Some(u) = self.users.get_mut(&id) {
                    u.speaking = on;
                }
            }
            Net::Presence { id, status } => {
                if let Some(u) = self.users.get_mut(&id) {
                    u.status = status;
                }
            }
            Net::Zone { id, zone } => {
                if let Some(u) = self.users.get_mut(&id) {
                    u.zone = zone;
                }
            }
            Net::Roster(members) => self.roster = members,
            Net::Emote { sender, recipient, emote } => {
                if emote == "wave" && recipient == self.me_id && sender != self.me_id && !self.waves.iter().any(|w| w.from == sender) {
                    let name = self.name_of(&sender, None);
                    self.say(format!("{name} waved at you"), now);
                    self.sounds.push(crate::sound::Sound::ReceiveWave);
                    self.waves.push(WaveIn { from: sender, name, at: now });
                }
            }
            Net::Waves(notes) => {
                // the notification list is the truth, except for a wave that arrived over gaia a moment ago
                let fresh: Vec<WaveIn> = self.waves.iter().filter(|w| now - w.at < 20.0 && !notes.iter().any(|n| n.from == w.from)).cloned().collect();
                self.waves = notes.into_iter().map(|n| WaveIn { name: if n.name.is_empty() { self.name_of(&n.from, None) } else { n.name }, from: n.from, at: now }).collect();
                self.waves.dedup_by(|a, b| a.from == b.from);
                self.waves.extend(fresh);
            }
            Net::Chat(ev) => self.apply_chat(ev, now),
            Net::Mode { id, mode } => {
                if let Some(u) = self.users.get_mut(&id) {
                    u.mode = mode;
                }
            }
            Net::ClusterToken { conversation_id, token } => {
                if let Some(c) = self.cluster.as_mut().filter(|c| c.conversation_id == conversation_id && c.token.is_none()) {
                    eprintln!("[{now:6.1}] call token for the meeting fetched over REST");
                    c.token = Some(token);
                    self.sync_call();
                }
            }
            Net::Cluster(c) => {
                self.clusters_seen += 1;
                eprintln!("[{now:6.1}] gaia cluster event: {}", match &c {
                    None => "none (left / alone)".to_string(),
                    Some(c) => format!("conversation {}, {} user(s), token: {}", c.conversation_id, c.users.len(), match (&c.token, &c.unsupported) {
                        (Some(t), _) => format!("livekit room {}", t.room_id),
                        (None, Some(p)) => p.clone(),
                        (None, None) => "missing (asking over REST)".into(),
                    }),
                });
                let before = self.cluster.as_ref().map(|c| c.conversation_id.clone());
                self.cluster = c;
                if self.call.left_alone && self.cluster.as_ref().is_none_or(|c| c.users.len() > 1) {
                    // someone is back (or the meeting is gone): the room we left for being alone is fine to join again
                    self.call.left_alone = false;
                    self.call.ignore_room = None;
                }
                if self.cluster.is_none() && self.cur_zone_id.is_none() && self.left_zone.is_none() {
                    // a call outside the meeting areas that we left, and have now walked away from: going back is a new visit
                    self.call.ignore_room = None;
                }
                self.sync_call();
                let after = self.cluster.as_ref().map(|c| c.conversation_id.clone());
                if after != before && after.is_some() && self.chat.open && self.chat.tab == crate::chatstate::Tab::Area {
                    let tab = self.chat.tab.clone();
                    self.select_tab(tab); // asks for the new meeting's chat
                }
            }
            _ => {}
        }
    }

    /// If the saved position is off the map, move to the room's spawn point.
    fn check_spawn(&mut self) {
        let Some(me) = self.users.get(&self.me_id) else { return };
        if self.world.void(me.x, me.y) {
            self.respawn();
        }
    }

    pub fn respawn(&mut self) {
        if let (Some((sx, sy)), Some(me)) = (self.spawn, self.users.get_mut(&self.me_id)) {
            (me.x, me.y, me.tx, me.ty) = (sx, sy, sx, sy);
            self.path = None;
            self.outbox.push(Cmd::Move(sx, sy));
            self.dirty = true;
        }
    }

    pub fn teleport(&mut self, mut gx: f32, mut gy: f32) {
        if !self.world.floors.contains(&(tile(gx), tile(gy))) {
            return;
        }
        if self.world.blocked(gx, gy) {
            gx = (tile(gx) as f32 + 0.5) * T;
            gy = (tile(gy) as f32 + 0.5) * T;
        }
        if let Some(me) = self.users.get_mut(&self.me_id) {
            (me.x, me.y, me.tx, me.ty) = (gx, gy, gx, gy);
        }
        self.path = None;
        self.outbox.push(Cmd::Move(gx, gy));
        self.dirty = true;
    }

    /// Left and right edge of the map: between the sidebar and the chat panel.
    pub fn click(&mut self, wx: f32, wy: f32, shift: bool, now: f64) {
        if self.confirm_leave.is_some() {
            return;
        }
        if self.leaves_zone(wx, wy) && self.world.floors.contains(&(tile(wx), tile(wy))) {
            return self.ask_leave(LeaveAsk::WalkOut(Some((wx, wy, shift))));
        }
        if shift {
            return self.teleport(wx, wy);
        }
        let Some(me) = self.me() else { return };
        let from = (me.x, me.y);
        match self.world.find_path(from, (wx, wy)) {
            Some((p, goal)) => {
                self.path = Some(p);
                self.path_goal = goal;
                self.stuck = 0.0;
            }
            None if self.world.floors.contains(&(tile(wx), tile(wy))) => {
                self.say("no walking route: Shift+click to teleport", now)
            }
            None => {}
        }
        self.dirty = true;
    }

    /// Where to stand at our desk in this room, once the desks and who owns them are known: the middle of the table's
    /// area (the desk's own spot is at a corner of it), or the desk's spot when it is in no area.
    pub fn my_desk(&self) -> Option<(f32, f32)> {
        let owners = self.desk_owners.as_ref()?;
        let (x, y) = owners.iter().find(|d| d.owner == self.me_id && d.room == self.room_def).and_then(|d| self.desks.get(&d.desk)).copied()?;
        Some(self.world.zone_at(x, y).map_or((x, y), |z| (z.x, z.y)))
    }

    /// `at` itself when nobody is there, else the spot beside it closest to us: not touching anyone, in the same meeting
    /// area, with no wall in between. With no room beside it: the closest free spot in the area, and in a packed area the
    /// one with the most room around it (the call needs us inside, even if that means touching someone).
    pub fn spot_by(&self, at: (f32, f32)) -> Option<(f32, f32)> {
        let touches = |p: (f32, f32)| self.users.values().any(|u| u.id != self.me_id && (u.tx - p.0).hypot(u.ty - p.1) < APART);
        if !touches(at) {
            return Some(at);
        }
        let zone = |p: (f32, f32)| self.world.zone_at(p.0, p.1).map(|z| z.id.as_str());
        let here = self.me().map_or(at, |m| (m.x, m.y));
        let from_here = |p: &(f32, f32)| (p.0 - here.0).hypot(p.1 - here.1);
        let beside = [1.02, 1.5, 2.0, 3.0].iter().find_map(|k| {
            (0..24)
                .map(|i| (i as f32 * std::f32::consts::TAU / 24.0).sin_cos())
                .map(|(s, c)| (at.0 + c * APART * k, at.1 + s * APART * k))
                .filter(|&p| !self.world.blocked(p.0, p.1) && !touches(p) && zone(p) == zone(at))
                .filter(|&p| {
                    let end = self.world.step(at, p.0 - at.0, p.1 - at.1);
                    (end.0 - p.0).hypot(end.1 - p.1) < 1.0
                })
                .min_by(|a, b| from_here(a).total_cmp(&from_here(b)))
        });
        if beside.is_some() {
            return beside;
        }
        let Some(z) = self.world.zone_at(at.0, at.1) else { return self.world.nearest(at, |p| !touches(p)) };
        // how much room there is around a point, up to not touching anyone; then how close it is
        let room = |p: (f32, f32)| self.users.values().filter(|u| u.id != self.me_id).map(|u| (u.tx - p.0).hypot(u.ty - p.1)).fold(APART, f32::min);
        const N: i32 = 12;
        let (hx, hy) = (z.sx * crate::world::ZK / N as f32, z.sy * crate::world::ZK / N as f32);
        let mut spots: Vec<(f32, f32)> = (1 - N..N)
            .flat_map(|i| (1 - N..N).map(move |j| (i, j)))
            .map(|(i, j)| (z.x + i as f32 * hx, z.y + j as f32 * hy))
            .filter(|&p| !self.world.blocked(p.0, p.1) && zone(p) == zone(at))
            .collect();
        let from_at = |p: (f32, f32)| (p.0 - at.0).hypot(p.1 - at.1);
        spots.sort_by(|&a, &b| room(b).total_cmp(&room(a)).then(from_at(a).total_cmp(&from_at(b))));
        spots.into_iter().take(8).find(|&p| self.world.find_path(here, p).is_some())
    }

    /// A click on the map. On someone's avatar it walks up to them, not onto them.
    pub fn click_map(&mut self, wx: f32, wy: f32, shift: bool, now: f64) {
        let who = self.users.values().find(|u| u.id != self.me_id && (u.x - wx).hypot(u.y - wy) < 40.0).map(|u| (u.tx, u.ty));
        let (x, y) = who.filter(|_| !shift).and_then(|p| self.spot_by(p)).unwrap_or((wx, wy));
        self.click(x, y, shift, now);
    }

    /// We have a desk in this room and are not standing at it (the desk button is worth showing).
    pub fn away_from_desk(&self) -> bool {
        match (self.my_desk(), self.me()) {
            (Some(d), Some(me)) => !self.at_desk(d, (me.x, me.y)),
            _ => false,
        }
    }

    /// Standing at the desk: anywhere in the meeting zone its spot is in (the table around it). A desk outside every
    /// zone is never reached.
    fn at_desk(&self, desk: (f32, f32), here: (f32, f32)) -> bool {
        match (self.world.zone_at(desk.0, desk.1), self.world.zone_at(here.0, here.1)) {
            (Some(a), Some(b)) => a.id == b.id,
            _ => false,
        }
    }

    /// Walk to the desk assigned to us in this room (Ctrl+D), the way SoWork's own client does: an ordinary walk.
    pub fn go_to_desk(&mut self, now: f64) {
        if self.desk_owners.is_none() {
            return self.say("Still looking up the desks, try again in a moment", now);
        }
        match self.my_desk().map(|d| self.spot_by(d).unwrap_or(d)) {
            Some((x, y)) => {
                self.say("Walking to your desk", now);
                self.click(x, y, false, now);
            }
            None => self.say("You have no desk in this room", now),
        }
    }

    /// Benchmark mode, every frame: note when the office is in; when the script says so, walk to the person; once in
    /// their call, turn on what the scenario wants.
    fn bench_step(&mut self, now: f64) {
        use crate::bench::{mark, Stage};
        let Some(mut b) = self.bench.take() else { return };
        match b.stage {
            Stage::Loading => {
                let floors = self.world.floors.len();
                if floors != b.map.0 {
                    b.map = (floors, now);
                } else if floors > 0 && now - b.map.1 >= 1.0 && self.me().is_some() && !self.desk_at_start && self.path.is_none() && !self.moving {
                    // in once the map holds and the walk to the desk (if any) is over
                    b.stage = Stage::Office;
                    mark("office");
                }
            }
            Stage::Walking if self.call.joined.is_some() && self.call.joined != b.from => {
                b.stage = Stage::Joined;
                if b.mic {
                    self.media_out.push(MediaCmd::Mic(true));
                }
                if b.cam {
                    self.media_out.push(MediaCmd::Camera(true));
                }
                mark("joined");
            }
            Stage::Office | Stage::Walking if b.join.is_some() && b.go() && now - b.walked_at >= 15.0 && self.path.is_none() && !self.moving => {
                let name = b.join.clone().unwrap_or_default();
                let who = crate::directory::people(self).into_iter().find(|p| p.online && !p.me && p.name.eq_ignore_ascii_case(&name));
                match who.and_then(|p| crate::directory::join_target(self, &p.id)) {
                    Some(((x, y), _)) => {
                        self.click(x, y, false, now);
                        b.walked_at = now;
                        if b.stage == Stage::Office {
                            b.stage = Stage::Walking;
                            b.from = self.call.joined.clone();
                            mark("walking");
                        }
                    }
                    None if now - b.walked_at >= 15.0 => {
                        b.walked_at = now;
                        mark(&format!("waiting: {name} is not online here"));
                    }
                    None => {}
                }
            }
            _ => {}
        }
        self.bench = Some(b);
    }

    /// The walk to our desk at start-up: once the desks, who owns them and our position are known and the map has
    /// stopped arriving (a second without change: a route over half a map is cut short, or blocked where we stand). Not
    /// when we have no desk here, are at it already, or started walking ourselves first. A route not found yet is
    /// tried again each second, ten times.
    fn walk_to_desk_at_start(&mut self, now: f64) {
        if !self.desk_at_start {
            return;
        }
        if self.path.is_some() || self.moving {
            self.desk_at_start = false; // the user is going somewhere: leave them be
            return;
        }
        let Some(owners) = &self.desk_owners else { return };
        if !owners.iter().any(|d| d.owner == self.me_id) {
            self.desk_at_start = false;
            return;
        }
        let floors = self.world.floors.len();
        if floors != self.desk_map.0 {
            self.desk_map = (floors, now); // the map is still coming in
            return;
        }
        if floors == 0 || now - self.desk_map.1 < 1.0 {
            return;
        }
        let (Some(me), false) = (self.me(), self.room_def.is_empty()) else { return };
        let here = (me.x, me.y);
        let Some(desk) = self.my_desk() else {
            if self.desks.is_empty() {
                return; // this room's desks have not arrived yet
            }
            self.desk_at_start = false; // our desk is in another room
            return;
        };
        if self.at_desk(desk, here) {
            eprintln!("[{now:6.1}] desk: already at it");
            self.desk_at_start = false;
            return;
        }
        let desk = self.spot_by(desk).unwrap_or(desk);
        match self.world.find_path(here, desk) {
            Some((p, goal)) => {
                eprintln!("[{now:6.1}] desk: walking from {here:?} to {desk:?} ({} waypoints, map {floors} tiles)", p.len());
                self.path = Some(p);
                self.path_goal = goal;
                self.stuck = 0.0;
                self.desk_at_start = false;
                self.say("Walking to your desk", now);
            }
            None => {
                self.desk_tries += 1;
                eprintln!("[{now:6.1}] desk: no route from {here:?} to {desk:?} yet (try {}, map {floors} tiles)", self.desk_tries);
                self.desk_map.1 = now; // try again in a second
                if self.desk_tries >= 10 {
                    self.desk_at_start = false;
                }
            }
        }
    }

    /// Start or stop recording the call (R, or the record button). The files are named after the meeting area.
    pub fn toggle_record(&mut self, now: f64) {
        if self.call.joined.is_none() {
            return self.say("Not in a meeting", now);
        }
        if self.call.recording.is_some() {
            self.media_out.push(MediaCmd::Record(None));
        } else {
            let zone = self.cur_zone_id.as_ref().and_then(|id| self.world.zones.iter().find(|z| &z.id == id)).and_then(|z| z.name.clone());
            self.media_out.push(MediaCmd::Record(Some(zone.unwrap_or_else(|| "Meeting".into()))));
            self.say("Starting the recording…", now);
        }
    }

    /// Closes the transcript notice, unless a transcript is still being made.
    pub fn dismiss_transcript(&mut self) {
        use crate::transcribe::Status;
        if self.transcript.as_ref().is_some_and(|(s, _)| matches!(s, Status::Done(_) | Status::Failed(_))) {
            self.transcript = None;
            self.dirty = true;
        }
    }

    /// The recording's elapsed time as "12:34", while one runs.
    pub fn rec_clock(&self) -> Option<String> {
        self.call.recording.map(|t| {
            let s = t.elapsed().as_secs();
            if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
        })
    }

    /// Raise or lower our hand in the meeting (H, or the hand button).
    pub fn toggle_hand(&mut self, now: f64) {
        if self.call.joined.is_none() {
            return self.say("Not in a meeting", now);
        }
        self.call.hand = match self.call.hand {
            Some(_) => None,
            None => Some(unix_ms()),
        };
        self.media_out.push(MediaCmd::Hand(self.call.hand));
        if self.call.hand.is_some() {
            self.sounds.push(crate::sound::Sound::RaiseHand);
        }
        self.dirty = true;
    }

    /// Join or leave the LiveKit room that matches the latest `cluster` event.
    fn sync_call(&mut self) {
        let want = self.cluster.as_ref().and_then(|c| c.token.clone());
        if want.as_ref().map(|t| &t.room_id) != self.call.ignore_room.as_ref() && want.is_some() {
            self.call.ignore_room = None; // the server moved us to a different conversation
        }
        let want = want.filter(|t| Some(&t.room_id) != self.call.ignore_room.as_ref());
        match (want, &self.call.want) {
            (Some(t), cur) if cur.as_deref() != Some(t.room_id.as_str()) => {
                self.call.want = Some(t.room_id.clone());
                let portrait = self.me().and_then(|m| m.portrait.clone());
                self.media_out.push(MediaCmd::Join { url: format!("wss://{}", t.api_host), token: t.token, room_id: t.room_id, portrait });
            }
            (None, Some(_)) => {
                self.call.want = None;
                self.media_out.push(MediaCmd::Leave);
            }
            _ => {}
        }
        if self.cluster.as_ref().and_then(|c| c.token.as_ref()).is_none() {
            // no meeting (or no way in) any more: nothing to rejoin, and the next drop starts the back-off afresh
            self.call.rejoin_at = None;
            self.call.drops = 0;
        }
    }

    /// Ask for a "Press F1 to talk" notification, unless we are unmuted or just showed one.
    fn hint_talk(&mut self, now: f64) {
        if self.call.mic || now - self.last_hint < 60.0 {
            return;
        }
        self.last_hint = now;
        self.hint_out = true;
    }

    /// The window gained or lost focus. Leaving it during a meeting while muted reminds the user of the talk key.
    pub fn set_focused(&mut self, focused: bool, now: f64) {
        self.focused = focused;
        if !focused && self.call.joined.is_some() {
            self.hint_talk(now);
        }
    }

    /// Push to talk. `Down`/`Up` hold the mic open (only if it was muted); `Toggle` is for shortcuts that cannot report a release.
    pub fn talk(&mut self, act: crate::talk::TalkAct, now: f64) {
        use crate::talk::TalkAct;
        if self.call.joined.is_none() {
            return self.say("Not in a meeting", now);
        }
        match act {
            TalkAct::Down if !self.call.mic => {
                self.talk_held = true;
                self.media_out.push(MediaCmd::Mic(true));
            }
            TalkAct::Up if self.talk_held => {
                self.talk_held = false;
                self.media_out.push(MediaCmd::Mic(false));
            }
            TalkAct::Toggle => self.toggle_mic(),
            _ => {}
        }
    }

    pub fn toggle_noise_cancel(&mut self, now: f64) {
        self.noise_cancel = !self.noise_cancel;
        crate::calls::save_noise_cancel(self.noise_cancel);
        self.media_out.push(MediaCmd::NoiseCancel(self.noise_cancel));
        self.say(if self.noise_cancel { "Noise cancellation on" } else { "Noise cancellation off" }, now);
    }

    pub fn toggle_mic(&mut self) {
        if self.call.joined.is_some() {
            self.media_out.push(MediaCmd::Mic(!self.call.mic));
        }
    }

    /// A click on the meeting dock. Header drags are handled by the window.
    pub fn dock_press(&mut self, hit: Hit, now: f64) {
        self.dirty = true;
        match hit {
            Hit::Ctl(Ctl::FullToggle) => self.dock.full = !self.dock.full,
            Hit::Ctl(Ctl::Chat) => self.reveal_chat(),
            Hit::Ctl(Ctl::Mic) => self.toggle_mic(),
            Hit::Ctl(Ctl::Cam) => self.toggle_cam(now),
            Hit::Ctl(Ctl::Share) => self.toggle_share(),
            Hit::Ctl(Ctl::NoiseCancel) => self.toggle_noise_cancel(now),
            Hit::Ctl(Ctl::LowData) => self.toggle_low_data(now),
            Hit::Ctl(Ctl::Hand) => self.toggle_hand(now),
            Hit::Ctl(Ctl::Record) => self.toggle_record(now),
            Hit::Ctl(Ctl::Leave) => self.leave_to_desk(now),
            Hit::TileBtn(_, TileBtn::Fullscreen) => self.dock.tile_full = !self.dock.tile_full,
            Hit::TileBtn(id, TileBtn::Pin) => {
                self.dock.tile_full = false;
                self.dock.pinned = if self.dock.pinned.as_deref() == Some(id.as_str()) { None } else { Some(id) };
            }
            // stubs, as requested: the buttons exist (as in omoffice) but acting on other people is not implemented
            Hit::TileBtn(id, TileBtn::Mute) => {
                if id != "self" && !self.call.peer_muted.contains(&id) {
                    let name = self.users.get(&id).map_or_else(|| "them".to_string(), |u| u.name.clone());
                    self.media_out.push(MediaCmd::AskToMute(id));
                    self.say(format!("Asked {name} to mute"), now);
                }
            }
            Hit::TileBtn(id, TileBtn::LowerHand) => {
                let name = self.name_of(&id, None);
                self.media_out.push(MediaCmd::LowerHand(id));
                self.say(format!("Lowered {name}'s hand"), now);
            }
            _ => {}
        }
    }

    /// Open the profile panel, or close it if it is open.
    pub fn toggle_profile(&mut self) {
        self.profile = match self.profile {
            Some(_) => None,
            None => Some(crate::profile::Profile::new()),
        };
        self.dirty = true;
    }

    /// The noise cancellation slider was let go: remember where.
    pub fn end_slide(&mut self) {
        if let Some(p) = self.profile.as_mut().filter(|p| p.sliding) {
            p.sliding = false;
            crate::calls::save_noise_strength(self.noise_strength);
        }
    }

    /// Something in the profile panel was clicked or chosen.
    pub fn profile_act(&mut self, act: crate::profile::Act, now: f64) {
        use crate::devices::{self, Kind};
        use crate::profile::Act;
        if act == Act::LowData && self.profile.is_some() {
            return self.toggle_low_data(now);
        }
        let Some(p) = self.profile.as_mut() else { return };
        match act {
            Act::Logout => {
                self.profile = None;
                self.confirm_logout = true;
            }
            Act::Toggle(k) => p.open = if p.open == Some(k) { None } else { Some(k) },
            Act::Pick(k, id) => {
                p.open = None;
                if p.chosen.get(k) != id.as_deref() {
                    devices::choose(k, id.clone());
                    p.chosen = devices::chosen();
                    if k == Kind::Input {
                        p.meter = None; // let go of the old microphone first
                        p.meter = devices::Meter::start(id);
                    }
                    if k != Kind::Screen {
                        self.media_out.push(MediaCmd::Devices); // a share picks its screen when it starts
                    }
                }
            }
            Act::TestSound => self.sounds.push(crate::sound::Sound::ReceiveWave),
            Act::Strength(s) => {
                p.sliding = true; // until the button is let go (`end_slide`)
                self.noise_strength = s;
                crate::calls::set_noise_strength(s);
                if !self.noise_cancel {
                    self.toggle_noise_cancel(now); // setting a strength means wanting it
                }
            }
            Act::TestMic => {
                if !p.testing() {
                    p.mic_test = crate::calls::start_mic_test(self.noise_cancel);
                }
            }
            Act::LowData => {} // handled above
            Act::ChangePhoto => {
                p.photo_hover = false;
                self.outbox.push(Cmd::ChangePhoto);
                self.toast = Some(("Choose a picture for your profile…".into(), f64::MAX)); // until the upload answers
            }
            Act::Terminal => {
                self.profile = None;
                self.switch = Some(crate::mode::UiMode::Tui);
            }
            Act::PairPhone => {
                self.profile = None;
                self.pair_wanted = true;
            }
            Act::Close => self.profile = None,
            Act::Panel => p.open = None,
        }
        self.dirty = true;
    }

    /// Leaving = tell the server we are in no zone, drop the call, and do not rejoin until we walk out and back.
    pub fn leave_meeting(&mut self) {
        self.call.ignore_room = self.call.want.clone().or_else(|| self.call.joined.clone());
        self.call.left_alone = false;
        self.call.want = None;
        self.call.rejoin_at = None;
        self.media_out.push(MediaCmd::Leave);
        if self.cur_zone_id.is_some() {
            self.left_zone = self.cur_zone_id.clone();
            self.outbox.push(Cmd::Zone(None));
        }
    }

    /// In a call, and still in the area it belongs to.
    fn in_meeting(&self) -> bool {
        self.call.joined.is_some() && self.cur_zone_id.is_some() && self.left_zone.is_none()
    }

    /// Would standing at this point take us out of the meeting area?
    fn leaves_zone(&self, x: f32, y: f32) -> bool {
        self.in_meeting() && self.world.zone_at(x, y).map(|z| &z.id) != self.cur_zone_id.as_ref()
    }

    /// The leave button: leave the call and walk to our desk, or to the free spot closest to it when someone is there
    /// (closest to where we are when we have no desk in this room).
    pub fn leave_to_desk(&mut self, now: f64) {
        self.leave_meeting();
        self.path = None;
        self.dirty = true;
        let Some(here) = self.me().map(|m| (m.x, m.y)) else { return };
        let desk = self.my_desk();
        if let Some(d) = desk.filter(|&d| self.is_free(d)) {
            if !self.at_desk(d, here) {
                self.say("Walking to your desk", now);
                self.click(d.0, d.1, false, now);
            }
            return;
        }
        if desk.is_none() && self.is_free(here) {
            return;
        }
        match self.world.nearest(desk.unwrap_or(here), |p| self.is_free(p)) {
            Some((x, y)) => {
                self.say(if desk.is_some() { "Someone is at your desk: walking to a free spot near it" } else { "Walking to a free spot" }, now);
                self.click(x, y, false, now);
            }
            None => self.say("No free spot to walk to", now),
        }
    }

    /// Nobody else is here: not in the meeting area this point is in, or, outside of one, not next to it.
    fn is_free(&self, (x, y): (f32, f32)) -> bool {
        let zone = self.world.zone_at(x, y).map(|z| z.id.as_str());
        !self.users.values().filter(|u| u.id != self.me_id).any(|u| match zone {
            Some(z) => u.zone.as_deref() == Some(z) || self.world.zone_at(u.tx, u.ty).is_some_and(|o| o.id == z),
            None => (u.tx - x).hypot(u.ty - y) < 1.5 * T,
        })
    }

    /// Esc: close the innermost thing open or make the meeting small; with nothing left, ask to leave the meeting.
    pub fn escape(&mut self, now: f64) {
        if !self.back(now) && crate::meeting::visible(self) {
            self.ask_leave(LeaveAsk::ToDesk);
        }
    }

    fn ask_leave(&mut self, ask: LeaveAsk) {
        self.confirm_leave = Some(ask);
        self.keys = Keys::default();
        self.dirty = true;
    }

    /// The leave dialog's buttons. Yes leaves the call and carries on to where the user was heading.
    pub fn leave_choice(&mut self, confirm: bool, now: f64) {
        let Some(ask) = self.confirm_leave.take() else { return };
        self.keys = Keys::default(); // a key still held would ask again at once
        match ask {
            _ if !confirm => {}
            LeaveAsk::ToDesk => self.leave_to_desk(now),
            LeaveAsk::WalkOut(dest) => {
                self.leave_meeting();
                if let Some((x, y, shift)) = dest {
                    self.click(x, y, shift, now);
                }
            }
        }
        self.dirty = true;
    }

    /// The logout dialog's buttons.
    pub fn logout_choice(&mut self, confirm: bool) {
        self.confirm_logout = false;
        if confirm {
            self.logout_requested = true;
            self.status = "logging out…".into();
        }
        self.dirty = true;
    }

    pub fn toggle_cam(&mut self, now: f64) {
        if self.call.joined.is_none() {
            return;
        }
        if !self.call.cam && self.low_data() {
            return self.say(if self.visible { "Low data mode: the camera stays off" } else { "Video is paused while the app is hidden" }, now);
        }
        self.cam_paused = false;
        self.media_out.push(MediaCmd::Camera(!self.call.cam));
    }

    /// Low-data mode in effect: chosen by the user, or forced while the app is not on screen.
    pub fn low_data(&self) -> bool {
        self.low_data_user || !self.visible
    }

    fn policy_for(user_low: bool, visible: bool) -> crate::calls::VideoPolicy {
        let low = user_low || !visible;
        // screen shares keep coming in user-chosen low-data mode (people join a meeting for the shared screen), but
        // not while nothing is on screen
        crate::calls::VideoPolicy { send_camera: !low, recv_camera: !low, recv_screen: visible }
    }

    /// Low-data mode on or off (the dock button, settings, the terminal client's D), remembered in settings.json.
    pub fn toggle_low_data(&mut self, now: f64) {
        self.low_data_user = !self.low_data_user;
        crate::calls::save_setting("lowDataMode", self.low_data_user.into());
        if !self.update_policy(now, true) {
            // nothing changed in effect (the app is hidden): still say what the switch is now
            self.say(if self.low_data_user { "Low data mode on" } else { "Low data mode off" }, now);
        }
    }

    /// The app came on screen or went away (Android: resumed / suspended). `locked` says whether the screen is locked.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn set_visible(&mut self, visible: bool, now: f64) {
        if visible != self.visible {
            self.visible = visible;
            let in_call = self.call.joined.is_some();
            let _ = self.update_policy(now, in_call); // outside a call, going to the background is not news
        }
    }

    /// Tell the media thread when the effective policy changed, turn our camera off for it, and say what happened.
    /// False when the policy stayed the same.
    fn update_policy(&mut self, now: f64, announce: bool) -> bool {
        let p = Self::policy_for(self.low_data_user, self.visible);
        if p == self.policy_sent {
            return false;
        }
        let was_low = !self.policy_sent.recv_camera;
        self.policy_sent = p;
        self.media_out.push(MediaCmd::VideoPolicy(p));
        self.dirty = true;
        if !p.send_camera && self.call.cam {
            self.cam_paused = true; // the media thread turns it off and reports CameraState(false)
        }
        let low = self.low_data();
        if !announce {
            self.cam_paused &= low;
        } else if low && !was_low {
            let msg = if !self.visible && self.locked { "Screen locked: video paused" } else { "Low data mode: video paused" };
            self.say(msg, now);
        } else if !low && was_low {
            let msg = if std::mem::take(&mut self.cam_paused) { "Video back on. Camera stayed off: tap to turn it on" } else { "Video back on" };
            self.say(msg, now);
        }
        true
    }

    pub fn toggle_share(&mut self) {
        if self.call.joined.is_some() {
            self.media_out.push(MediaCmd::Share(!self.call.share));
        }
    }

    /// Collapses the sidebar to its avatars, or expands it again, and remembers the choice.
    pub fn toggle_sidebar(&mut self) {
        self.sidebar.collapsed = !self.sidebar.collapsed;
        self.sidebar.open = None;
        crate::calls::save_setting("sidebarCollapsed", self.sidebar.collapsed.into());
        self.dirty = true;
    }

    /// An on-screen button was pressed.
    pub fn sidebar_press(&mut self, hit: crate::directory::Hit, now: f64) {
        use crate::directory::{join_target, Hit};
        match hit {
            Hit::Collapse => self.toggle_sidebar(),
            Hit::Desk => self.go_to_desk(now),
            // a row of the narrow sidebar has no room for its menu: widen the sidebar first
            Hit::Row(key) if self.sidebar.collapsed => {
                self.toggle_sidebar();
                self.sidebar.open = Some(key);
            }
            Hit::Row(key) => self.sidebar.open = if self.sidebar.open.as_deref() == Some(key.as_str()) { None } else { Some(key) },
            Hit::Join(key) => {
                self.sidebar.open = None;
                match join_target(self, &key) {
                    Some(((x, y), name)) => {
                        self.say(format!("Walking to {name}"), now);
                        self.click(x, y, false, now);
                        self.sidebar.view = crate::directory::View::Main; // a narrow window shows the walk
                    }
                    None => self.say("Cannot find where to walk to", now),
                }
            }
            Hit::Wave(key) => {
                // a person, or everyone else in a meeting
                let targets: Vec<String> = match key.strip_prefix("zone:") {
                    Some(z) => crate::directory::people(self).into_iter().filter(|p| p.online && !p.me && p.zone.as_deref() == Some(z)).map(|p| p.id).collect(),
                    None => vec![key.clone()],
                };
                let names: Vec<String> = targets.iter().map(|t| self.name_of(t, None)).collect();
                if !targets.is_empty() {
                    self.sounds.push(crate::sound::Sound::SendWave);
                }
                for t in targets {
                    self.outbox.push(Cmd::Wave(t));
                }
                self.sidebar.open = None;
                if !names.is_empty() {
                    self.say(format!("Waved at {}", names.join(", ")), now);
                }
            }
            Hit::Message(key) => {
                self.sidebar.open = None;
                if key.starts_with("zone:") {
                    self.select_tab(crate::chatstate::Tab::Area); // the meeting we are in: its area chat
                    self.chat.focus = true;
                } else {
                    self.open_dm(&key);
                }
                self.reveal_chat();
            }
            Hit::Chat => self.reveal_chat(),
            Hit::WaveAccept(from) => {
                // accepting a wave means going to the person, as the official client does
                if let Some(((x, y), name)) = join_target(self, &from) {
                    self.say(format!("Walking to {name}"), now);
                    self.click(x, y, false, now);
                    self.sidebar.view = crate::directory::View::Main;
                } else {
                    self.say("Cannot find where they are", now);
                }
                self.waves.retain(|w| w.from != from);
                self.outbox.push(Cmd::WaveDone(from));
            }
            Hit::WaveDismiss(from) => {
                self.waves.retain(|w| w.from != from);
                self.outbox.push(Cmd::WaveDone(from));
            }
            Hit::Panel => {}
        }
        self.dirty = true;
    }

    pub fn apply_media(&mut self, ev: MediaEvent, now: f64) {
        // a new frame of a tile already shown repaints that tile only: the rest of the scene stays as drawn
        self.dirty = !matches!(&ev, MediaEvent::Video { key, .. } if self.call.tiles.iter().any(|t| &t.key == key));
        match ev {
            MediaEvent::Joined(r) => {
                eprintln!("[{now:6.1}] livekit joined {r}");
                self.call.joined = Some(r);
                if !self.focused {
                    self.hint_talk(now); // we joined while the window is out of sight: say how to unmute
                }
            }
            MediaEvent::Left => {
                // we still want a room and this is not the old one closing for a switch: the call dropped by itself (or
                // the join failed). Forget it was joined, so the next `sync_call` joins again, and retry shortly.
                let dropped = self.call.want.is_some() && (self.call.joined.is_none() || self.call.joined == self.call.want);
                eprintln!("[{now:6.1}] livekit left{}", if dropped { " without being asked" } else { "" });
                if dropped {
                    let wait = (2.0 * 2f64.powi(self.call.drops.min(4) as i32)).min(30.0);
                    self.call.drops += 1;
                    self.call.want = None;
                    self.call.rejoin_at = Some(now + wait);
                    eprintln!("[{now:6.1}] call dropped (try {}): joining again in {wait:.0}s", self.call.drops);
                }
                self.call.joined = None;
                self.call.mic = false;
                self.call.cam = false;
                self.call.share = false;
                self.call.tiles.clear();
                self.call.speakers.clear();
                self.call.peer_muted.clear();
                self.call.hand = None;
                self.call.hands.clear();
                self.call.talking_since = None;
                self.call.recording = None;
                self.call.peers = None;
                self.call.had_peers = false;
                self.call.alone_since = None;
                self.cam_paused = false;
                self.dock.pinned = None;
                self.dock.tile_full = false;
                self.dock.last_auto = None;
                for u in self.users.values_mut() {
                    u.speaking = false;
                }
            }
            MediaEvent::Error(e) => {
                eprintln!("[{now:6.1}] media error: {e}");
                self.say(e, now)
            }
            MediaEvent::MicState(on) => {
                self.call.mic = on;
            }
            MediaEvent::CameraState(on) => {
                if on != self.call.cam {
                    self.outbox.push(Cmd::Camera(on)); // gaia shows the camera indicator to others
                }
                self.call.cam = on;
            }
            MediaEvent::ShareState(on) => self.call.share = on,
            MediaEvent::Recording(on) => {
                if on != self.call.recording.is_some() {
                    // the others cannot see that we record: say so in the meeting's chat
                    let me = self.me().map_or_else(|| "Someone".to_string(), |m| m.name.clone());
                    if let Some(conversation) = self.conversation() {
                        let text = format!("{me} {} recording this meeting", if on { "started" } else { "stopped" });
                        self.chat_out.push(crate::chat::ChatCmd::SendArea { conversation, text });
                    }
                    self.say(if on { "Recording" } else { "Recording stopped" }, now);
                }
                self.call.recording = on.then(std::time::Instant::now);
            }
            MediaEvent::Transcript(status) => {
                use crate::transcribe::Status;
                if matches!(status, Status::Done(_) | Status::Failed(_)) {
                    eprintln!("[{now:6.1}] {}", status.line());
                    crate::notify::message(&status.line()); // it may well finish after the call, with the window hidden
                }
                self.transcript = Some((status, now));
            }
            MediaEvent::Info(msg) => {
                eprintln!("[{now:6.1}] {msg}");
                self.say(msg, now);
            }
            MediaEvent::AskedToMute { from } => {
                // like the official client: only act if our mic is actually on
                if self.call.mic {
                    let who = self.users.get(&from).map_or_else(|| "Someone".to_string(), |u| u.name.clone());
                    self.media_out.push(MediaCmd::Mic(false));
                    self.say(format!("{who} asked you to mute"), now);
                }
            }
            MediaEvent::Peers(p) => {
                if !p.is_empty() {
                    self.call.had_peers = true;
                    self.call.alone_since = None;
                } else if self.call.had_peers && self.call.alone_since.is_none() {
                    eprintln!("[{now:6.1}] everyone else left the call: leaving it in {ALONE_GRACE:.0}s unless someone joins");
                    self.call.alone_since = Some(now);
                }
                self.call.peers = Some(p);
            }
            MediaEvent::HandSetBy { from, raised } => {
                // like SoWork's client: the message says what our hand should be, and we set it ourselves
                if raised != self.call.hand.is_some() {
                    self.toggle_hand(now);
                    let who = self.name_of(&from, None);
                    self.say(format!("{who} {} your hand", if raised { "raised" } else { "lowered" }), now);
                }
            }
            MediaEvent::Hands(ids) => {
                // a chime for each hand that just went up, as SoWork's client does
                if ids.iter().any(|id| !self.call.hands.contains_key(id)) {
                    self.sounds.push(crate::sound::Sound::RaiseHand);
                }
                let at = unix_ms();
                self.call.hands = ids.into_iter().map(|id| { let t = self.call.hands.get(&id).copied().unwrap_or(at); (id, t) }).collect();
            }
            MediaEvent::PeerMuted(id, m) => {
                if m { self.call.peer_muted.insert(id); } else { self.call.peer_muted.remove(&id); }
            }
            MediaEvent::Speakers(ids) => {
                let was = self.users.get(&self.me_id).is_some_and(|m| m.speaking);
                self.call.speakers = ids.into_iter().collect();
                for u in self.users.values_mut() {
                    u.speaking = self.call.speakers.contains(&u.id);
                }
                let is = self.call.speakers.contains(&self.me_id);
                if is != was {
                    self.outbox.push(Cmd::Speech(is)); // tells gaia, which draws our ring for everyone else
                }
                self.call.talking_since = if is { self.call.talking_since.or(Some(now)) } else { None };
            }
            MediaEvent::Video { key, name, w, h, rgba } => {
                if rgba.len() != (w * h * 4) as usize {
                    return;
                }
                let img = Frame { w, h, rgba };
                match self.call.tiles.iter_mut().find(|t| t.key == key) {
                    Some(t) => (t.name, t.img) = (name, img),
                    None => {
                        // a screen share starting is pinned once by default (omoffice MeetingPanel)
                        if key.ends_with(":screen") && self.dock.last_auto.as_deref() != Some(key.as_str()) {
                            self.dock.pinned = Some(format!("content:{key}"));
                            self.dock.last_auto = Some(key.clone());
                        }
                        self.call.tiles.push(Tile { key, name, img })
                    }
                }
            }
            MediaEvent::VideoGone(key) => {
                self.call.tiles.retain(|t| t.key != key);
                if self.dock.last_auto.as_deref() == Some(key.as_str()) {
                    self.dock.last_auto = None;
                }
                if self.dock.pinned.as_deref() == Some(format!("content:{key}").as_str()) {
                    self.dock.pinned = None;
                    self.dock.tile_full = false;
                }
            }
        }
    }

    /// One step of the mouse wheel: 10% in or out, remembered.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn zoom(&mut self, up: bool) {
        self.set_zoom(self.scale * if up { 1.1 } else { 1.0 / 1.1 });
        self.save_zoom();
    }

    /// Set the map's zoom, within its bounds, without saving it (a pinch calls this on every move).
    pub fn set_zoom(&mut self, s: f32) {
        let s = if s.is_finite() { s.clamp(0.08, 1.5) } else { self.scale };
        if s != self.scale {
            self.scale = s;
            self.dirty = true;
        }
    }

    /// Remember the zoom (`guiZoom`), once a wheel step or a pinch is over.
    pub fn save_zoom(&self) {
        crate::calls::save_setting("guiZoom", self.scale.into());
    }

    /// Back (Android's back button or gesture): close the innermost thing open. False when nothing was open, and
    /// the app should go to the background.
    pub fn back(&mut self, now: f64) -> bool {
        use crate::directory::View;
        self.dirty = true;
        if matches!(self.login, Some(LoginPhase::Scanning)) {
            self.login_act = Some(LoginAct::Cancel); // back stops the camera
        } else if self.pair_code.is_some() {
            self.pair_code = None;
        } else if self.confirm_logout {
            self.logout_choice(false);
        } else if self.confirm_leave.is_some() {
            self.leave_choice(false, now);
        } else if self.profile.as_ref().is_some_and(|p| p.open.is_some()) {
            self.profile_act(crate::profile::Act::Panel, now);
        } else if self.profile.is_some() {
            self.profile_act(crate::profile::Act::Close, now);
        } else if self.chat.focus {
            self.chat.focus = false;
        } else if self.sidebar.open.is_some() {
            self.sidebar.open = None;
        } else if self.dock.tile_full {
            self.dock.tile_full = false;
        } else if self.dock.full && !self.sidebar.mobile && crate::meeting::visible(self) {
            self.dock.full = false;
        } else if self.sidebar.mobile && self.sidebar.view != View::Main {
            self.sidebar.view = View::Main;
        } else {
            self.dirty = false;
            return false;
        }
        true
    }

    /// The window's zoom as it was last left (`guiZoom` in settings.json).
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn restore_zoom(&mut self) {
        if let Some(s) = crate::calls::setting("guiZoom").as_f64() {
            self.scale = (s as f32).clamp(0.08, 1.5);
        }
    }

    /// Flip between available and away (the availability button, Ctrl+B), and say which one we are now.
    pub fn toggle_available(&mut self, now: f64) {
        let a = !self.available;
        self.set_available(a);
        self.say(if a { "You are now available" } else { "You are now away" }, now);
    }

    pub fn set_available(&mut self, a: bool) {
        self.available = a;
        self.outbox.push(Cmd::Available(a)); // gaia cluster_mode
        self.outbox.push(Cmd::Presence { away: !a }); // REST presence status, as SoWork's own client does
        self.dirty = true;
    }

    /// True while something animates (walking, a path, avatars gliding) so the window keeps ticking.
    pub fn is_active(&self) -> bool {
        let k = self.keys;
        self.moving
            || self.path.is_some()
            || self.profile.as_ref().is_some_and(|p| p.meter.is_some()) // the level meter moves
            || (self.call.hand.is_some() && self.call.talking_since.is_some()) // the hand may go down in a moment
            || self.call.rejoin_at.is_some() // a dropped call is joined again in a moment
            || self.call.alone_since.is_some() // a call nobody else is in is left in a moment
            || k.up || k.down || k.left || k.right
            || self.users.values().any(|u| u.id != self.me_id && (u.tx - u.x).hypot(u.ty - u.y) > 0.5)
    }

    /// Advance the simulation. Returns true if the screen needs a redraw (movement or events).
    pub fn update(&mut self, dt: f32, now: f64) -> bool {
        self.bench_step(now);
        if self.call.rejoin_at.is_some_and(|t| now >= t) {
            self.call.rejoin_at = None;
            eprintln!("[{now:6.1}] rejoining the call");
            self.sync_call();
        }
        if self.call.joined.is_some() && self.call.alone_since.is_some_and(|t| now - t >= ALONE_GRACE) {
            eprintln!("[{now:6.1}] alone in the call: leaving it");
            self.call.alone_since = None;
            self.call.ignore_room = self.call.joined.clone();
            self.call.left_alone = true;
            self.call.want = None;
            self.call.rejoin_at = None;
            self.media_out.push(MediaCmd::Leave);
            self.say("everyone else left: call closed", now);
        }
        if self.world.rebuild_if_dirty() {
            self.check_spawn();
            self.dirty = true;
        }
        if self.call.hand.is_some() && self.call.talking_since.is_some_and(|t| now - t >= 1.0) {
            // we got the word: after a second of speaking the hand goes down by itself
            self.call.hand = None;
            self.media_out.push(MediaCmd::Hand(None));
            self.say("Hand lowered", now);
        }
        if self.toast.as_ref().is_some_and(|(_, until)| now > *until) {
            self.toast = None;
            self.dirty = true;
        }
        if let Some((_, until)) = &self.pair_code {
            // the sign-in code does not stay on screen; until then its countdown moves
            if crate::pairing::unix_secs() > *until {
                self.pair_code = None;
            }
            self.dirty = true;
        }
        if self.transcript.as_ref().is_some_and(|(s, at)| matches!(s, crate::transcribe::Status::Done(_)) && now - at > 15.0) {
            self.transcript = None;
            self.dirty = true;
        }
        if let Some(t) = self.call.recording {
            let secs = t.elapsed().as_secs();
            if secs != self.call.rec_shown {
                self.call.rec_shown = secs; // the recording clock ticks
                self.dirty = true;
            }
        }
        self.walk_to_desk_at_start(now);
        let mut active = self.moving || self.path.is_some() || self.profile.as_ref().is_some_and(|p| p.meter.is_some());
        let k = self.keys;
        let (mut dx, mut dy) = ((k.right as i32 - k.left as i32) as f32, (k.down as i32 - k.up as i32) as f32);
        if self.confirm_leave.is_some() {
            (dx, dy) = (0.0, 0.0); // frozen until answered
            self.path = None;
        }
        if (dx != 0.0 || dy != 0.0) && self.path.take().is_some() {
            self.dirty = true;
        }
        let me_id = self.me_id.clone();
        if let Some(me) = self.users.get(&me_id).cloned() {
            let mut p = (me.x, me.y);
            if dx == 0.0 && dy == 0.0 {
                if let Some(path) = &mut self.path {
                    while path.first().is_some_and(|w| (w.0 - p.0).hypot(w.1 - p.1) < 12.0) {
                        path.remove(0);
                    }
                    match path.first() {
                        Some(w) => (dx, dy) = (w.0 - p.0, w.1 - p.1),
                        None => self.path = None,
                    }
                }
            }
            let mut want = dx != 0.0 || dy != 0.0;
            if want {
                let l = dx.hypot(dy);
                // on a path, never step past the waypoint: a long frame overshot it by more than the 12 units that
                // count as reached, the next step came back and overshot the other way, and the avatar shuttled forever
                let len = if self.path.is_some() { (SPEED * dt).min(l) } else { SPEED * dt };
                let before = p;
                p = self.world.step(p, dx / l * len, dy / l * len);
                if self.leaves_zone(p.0, p.1) {
                    // the step would take us out of the meeting area: stay, and ask
                    (p, want) = (before, false);
                    self.path = None;
                    self.ask_leave(LeaveAsk::WalkOut(None));
                }
                if self.path.is_some() {
                    self.stuck = if (p.0 - before.0).hypot(p.1 - before.1) < len * 0.2 { self.stuck + dt } else { 0.0 };
                    if self.stuck > 0.4 {
                        eprintln!("[{now:6.1}] walk: stuck at {p:?} on the way to {:?}, stopping", self.path_goal);
                        self.path = None;
                    }
                }
                active = true;
            }
            if want != self.moving {
                self.moving = want;
                self.outbox.push(Cmd::Move(p.0, p.1));
                self.outbox.push(Cmd::State(if want { "walk" } else { "idle" }));
                self.last_send = now;
            } else if self.moving && now - self.last_send >= TICK {
                self.outbox.push(Cmd::Move(p.0, p.1));
                self.last_send = now;
            }
            if let Some(m) = self.users.get_mut(&me_id) {
                (m.x, m.y, m.tx, m.ty) = (p.0, p.1, p.0, p.1);
                m.state = if self.moving { "walk" } else { "idle" }.into();
            }
            // meeting zone: tell the server when we enter or leave one
            let real = self.world.zone_at(p.0, p.1).map(|z| z.id.clone());
            if real.is_none() || real != self.left_zone {
                self.left_zone = None; // walked out of the zone we left: a new visit may start a call again
            }
            let z = if real.is_some() && real == self.left_zone { None } else { real };
            if self.cur_zone.as_ref() != Some(&z) {
                let first = self.cur_zone.is_none();
                self.cur_zone = Some(z.clone());
                self.cur_zone_id = z.clone();
                if z.is_some() {
                    // a new visit: the meeting we left here before has the same room, and is fine to join again
                    self.call.ignore_room = None;
                    self.call.left_alone = false;
                }
                if !first || z.is_some() {
                    self.zone_sent += 1;
                    eprintln!("[{now:6.1}] zone -> {:?}{}", z, if self.dry { "  (dry run: NOT sent)" } else { "" });
                    self.outbox.push(Cmd::Zone(z));
                }
                self.dirty = true;
            }
        }
        for u in self.users.values_mut().filter(|u| u.id != me_id) {
            let d = (u.tx - u.x).hypot(u.ty - u.y);
            if d > 0.5 {
                let f = (SPEED * 1.2 * dt / d).min(1.0);
                u.x += (u.tx - u.x) * f;
                u.y += (u.ty - u.y) * f;
                active = true;
            }
        }
        let redraw = active || self.dirty;
        self.scene |= redraw;
        self.dirty = false;
        redraw
    }
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desks::Desk;

    #[test]
    fn ctrl_d_finds_our_desk_in_this_room() {
        let mut st = State::new("me", true);
        st.apply(Net::Desks { definition: "R1".into(), desks: vec![("d1".into(), 100.0, 200.0), ("d2".into(), 300.0, 400.0)] }, 0.0);
        st.go_to_desk(0.0);
        assert!(st.toast.as_ref().is_some_and(|(m, _)| m.contains("looking up")));
        let desk = |room: &str, desk: &str, owner: &str| Desk { room: room.into(), desk: desk.into(), owner: owner.into() };
        st.apply(Net::DeskOwners(vec![desk("R1", "d1", "ana"), desk("R2", "d2", "me")]), 0.0);
        st.go_to_desk(0.0);
        assert_eq!(st.toast.as_ref().unwrap().0, "You have no desk in this room", "our desk is in another room");
        st.apply(Net::DeskOwners(vec![desk("R1", "d2", "me")]), 0.0);
        st.go_to_desk(0.0);
        assert_eq!(st.toast.as_ref().unwrap().0, "Walking to your desk");
    }

    /// A 10x10-tile open floor with us on it.
    fn open_floor(at: (f32, f32)) -> State {
        let mut st = State::new("me", true);
        st.world.floors = (0..10).flat_map(|i| (0..10).map(move |j| (i, j))).collect();
        st.users.insert("me".into(), Avatar { id: "me".into(), x: at.0, y: at.1, tx: at.0, ty: at.1, ..Default::default() });
        st
    }

    #[test]
    fn a_long_frame_does_not_overshoot_the_target() {
        let mut st = open_floor((1.5 * T, 1.5 * T));
        st.desk_at_start = false;
        // 20 fps = 40 units a step. 420 away, the eleventh step ends 20 past the target, the next 20 short of it: both
        // outside the 12 units that count as arrived, so it used to shuttle around the target for ever
        let goal = (1.5 * T + 420.0, 1.5 * T);
        st.click(goal.0, goal.1, false, 0.0);
        assert_eq!(st.path.as_deref(), Some(&[goal][..]), "a straight walk");
        for i in 0..200 {
            st.update(0.05, i as f64 * 0.05);
            if st.path.is_none() {
                break;
            }
        }
        assert!(st.path.is_none(), "arrived instead of shuttling around the target");
        let me = st.me().unwrap();
        assert!((me.x - goal.0).abs() < 12.0 && (me.y - goal.1).abs() < 12.0, "at {:?}", (me.x, me.y));
    }

    #[test]
    fn anywhere_in_the_desks_zone_counts_as_at_the_desk() {
        // as in the office: the desk's spot near a corner of its table zone, more than a tile from the zone's far side
        let mut st = open_floor((7.5 * T, 7.5 * T));
        st.desk_at_start = false;
        st.world.zones.push(crate::world::Zone { id: "z".into(), x: 6.5 * T, y: 6.5 * T, sx: 1.5 * T / 1.1, sy: 1.5 * T / 1.1, meeting: true, name: None });
        st.apply(Net::Desks { definition: "R1".into(), desks: vec![("d1".into(), 5.5 * T, 5.5 * T)] }, 0.0);
        st.apply(Net::DeskOwners(vec![Desk { room: "R1".into(), desk: "d1".into(), owner: "me".into() }]), 0.0);
        assert!(!st.away_from_desk(), "in the desk's zone, two tiles from its spot");
        st.users.get_mut("me").unwrap().x = 4.5 * T;
        st.users.get_mut("me").unwrap().y = 5.5 * T;
        assert!(st.away_from_desk(), "a tile from its spot, but outside the zone");
        st.users.get_mut("me").unwrap().x = 9.5 * T;
        assert!(st.away_from_desk(), "outside the zone");
    }

    #[test]
    fn at_start_we_walk_to_our_desk_once_it_is_known() {
        let desk = |room: &str, owner: &str| Desk { room: room.into(), desk: "d1".into(), owner: owner.into() };
        let mut st = open_floor((1.5 * T, 1.5 * T));
        st.update(0.016, 0.0);
        assert!(st.path.is_none(), "nothing known yet");
        st.apply(Net::DeskOwners(vec![desk("R1", "me")]), 0.0);
        st.update(0.016, 0.0);
        assert!(st.path.is_none() && st.desk_at_start, "waits for the room's desks");
        st.apply(Net::Desks { definition: "R1".into(), desks: vec![("d1".into(), 6.5 * T, 6.5 * T)] }, 0.0);
        st.update(0.016, 0.5);
        assert!(st.path.is_none() && st.desk_at_start, "waits for the map to settle");
        st.world.floors.insert((10, 0)); // more of the map arrives
        st.update(0.016, 1.2);
        assert!(st.path.is_none(), "the wait starts again");
        st.update(0.016, 2.3);
        assert!(st.path.is_some() && !st.desk_at_start, "walks there, once");
        assert_eq!(st.toast.as_ref().unwrap().0, "Walking to your desk");

        let mut st = open_floor((1.5 * T, 1.5 * T));
        st.apply(Net::Desks { definition: "R1".into(), desks: vec![("d1".into(), 6.5 * T, 6.5 * T)] }, 0.0);
        st.apply(Net::DeskOwners(vec![desk("R2", "me")]), 0.0);
        st.update(0.016, 0.0);
        st.update(0.016, 1.5);
        assert!(st.path.is_none() && !st.desk_at_start, "our desk is in another room");

        // the desk's part of the map is not there yet: no message, tried again until it is
        let mut st = open_floor((1.5 * T, 1.5 * T));
        st.apply(Net::Desks { definition: "R1".into(), desks: vec![("d1".into(), 12.5 * T, 1.5 * T)] }, 0.0);
        st.apply(Net::DeskOwners(vec![desk("R1", "me")]), 0.0);
        st.update(0.016, 0.0);
        st.update(0.016, 1.5);
        assert!(st.path.is_none() && st.desk_at_start && st.toast.is_none(), "no route yet, nothing said");
        st.world.floors.extend((10..13).map(|i| (i, 1)));
        st.update(0.016, 2.0);
        st.update(0.016, 3.1);
        assert!(st.path.is_some(), "found once the map has it");

        let mut st = open_floor((1.5 * T, 1.5 * T));
        st.click(4.5 * T, 1.5 * T, false, 0.0);
        st.apply(Net::Desks { definition: "R1".into(), desks: vec![("d1".into(), 6.5 * T, 6.5 * T)] }, 0.0);
        st.apply(Net::DeskOwners(vec![desk("R1", "me")]), 0.0);
        st.update(0.016, 0.0);
        assert!(!st.desk_at_start && st.path_goal.0 < 5.0 * T, "we were already walking somewhere: no hijack");
    }

    /// In a call with our camera on, low-data mode off, whatever settings.json says.
    fn in_call_with_camera() -> State {
        let mut st = State::new("me", true);
        st.low_data_user = false;
        st.policy_sent = State::policy_for(false, true);
        st.apply_media(MediaEvent::Joined("room".into()), 0.0);
        st.apply_media(MediaEvent::CameraState(true), 0.0);
        st.media_out.clear();
        st
    }

    fn policies(st: &mut State) -> Vec<crate::calls::VideoPolicy> {
        st.media_out.drain(..).filter_map(|c| if let MediaCmd::VideoPolicy(p) = c { Some(p) } else { None }).collect()
    }

    #[test]
    fn the_zoom_stays_in_bounds() {
        let mut st = State::new("me", true);
        st.set_zoom(10.0);
        assert_eq!(st.scale, 1.5);
        st.set_zoom(0.0);
        assert_eq!(st.scale, 0.08);
        st.set_zoom(f32::NAN);
        assert_eq!(st.scale, 0.08);
        st.set_zoom(0.5);
        st.zoom(true);
        assert!((st.scale - 0.55).abs() < 1e-5);
    }

    #[test]
    fn back_closes_the_innermost_thing_first() {
        use crate::directory::View;
        let mut st = State::new("me", true);
        st.sidebar.mobile = true;
        st.sidebar.view = View::Chat;
        st.sidebar.open = Some("ana".into());
        st.chat.focus = true;
        st.dock.tile_full = true;
        st.toggle_profile();
        st.profile.as_mut().unwrap().open = Some(crate::devices::Kind::Output);
        st.confirm_logout = true;
        assert!(st.back(0.0) && !st.confirm_logout, "the logout question");
        assert!(st.back(0.0) && st.profile.as_ref().is_some_and(|p| p.open.is_none()), "the open list");
        assert!(st.back(0.0) && st.profile.is_none(), "settings");
        assert!(st.back(0.0) && !st.chat.focus, "the keyboard");
        assert!(st.back(0.0) && st.sidebar.open.is_none(), "a people-list menu");
        assert!(st.back(0.0) && !st.dock.tile_full, "a fullscreen tile");
        assert!(st.back(0.0) && st.sidebar.view == View::Main, "back to the office");
        assert!(!st.back(0.0), "nothing left: the app goes to the background");
        st.confirm_leave = Some(LeaveAsk::WalkOut(None));
        assert!(st.back(0.0) && st.confirm_leave.is_none(), "the leave question");
    }

    #[test]
    fn low_data_mode_stops_video_and_never_restarts_our_camera() {
        use crate::calls::VideoPolicy;
        let mut st = in_call_with_camera();
        st.toggle_low_data(1.0);
        assert!(st.low_data());
        assert_eq!(policies(&mut st), vec![VideoPolicy { send_camera: false, recv_camera: false, recv_screen: true }], "screen shares keep coming");
        assert_eq!(st.toast.as_ref().unwrap().0, "Low data mode: video paused");
        st.apply_media(MediaEvent::CameraState(false), 1.1); // the media thread turned it off
        st.toggle_cam(1.2);
        assert!(st.media_out.is_empty(), "the camera stays off while low");
        assert!(st.toast.as_ref().unwrap().0.contains("camera stays off"));
        st.toggle_low_data(2.0);
        assert_eq!(policies(&mut st), vec![VideoPolicy::default()]);
        assert!(!st.call.cam, "our camera does not come back by itself");
        assert_eq!(st.toast.as_ref().unwrap().0, "Video back on. Camera stayed off: tap to turn it on");
        st.toggle_cam(3.0);
        assert!(matches!(st.media_out.as_slice(), [MediaCmd::Camera(true)]));
    }

    #[test]
    fn hiding_the_app_forces_low_data_and_showing_it_restores_the_choice() {
        use crate::calls::VideoPolicy;
        let mut st = in_call_with_camera();
        st.locked = true;
        st.set_visible(false, 1.0);
        assert!(st.low_data() && !st.low_data_user);
        assert_eq!(policies(&mut st), vec![VideoPolicy { send_camera: false, recv_camera: false, recv_screen: false }], "nothing on screen: no video at all");
        assert_eq!(st.toast.as_ref().unwrap().0, "Screen locked: video paused");
        st.apply_media(MediaEvent::CameraState(false), 1.1);
        st.set_visible(false, 1.2);
        assert!(policies(&mut st).is_empty(), "no change, nothing sent");
        st.locked = false;
        st.set_visible(true, 2.0);
        assert_eq!(policies(&mut st), vec![VideoPolicy::default()]);
        assert!(!st.call.cam && st.toast.as_ref().unwrap().0.contains("Camera stayed off"));

        // chosen low data stays low on screen, but screen shares come back
        st.toggle_low_data(3.0);
        st.set_visible(false, 4.0);
        assert_eq!(policies(&mut st).last().copied(), Some(VideoPolicy { send_camera: false, recv_camera: false, recv_screen: false }));
        st.set_visible(true, 5.0);
        assert_eq!(policies(&mut st), vec![VideoPolicy { send_camera: false, recv_camera: false, recv_screen: true }]);
        assert!(st.low_data());
    }

    #[test]
    fn a_dropped_call_is_joined_again() {
        use crate::proto::{ClusterInfo, LkToken};
        let cluster = |room: &str| Net::Cluster(Some(ClusterInfo {
            id: "c".into(),
            conversation_id: format!("conv-{room}"),
            users: vec![("me".into(), "Me".into()), ("ana".into(), "Ana".into())],
            token: Some(LkToken { token: "t".into(), api_host: "lk.example".into(), room_id: room.into() }),
            unsupported: None,
        }));
        let joins = |st: &mut State| st.media_out.drain(..).filter(|c| matches!(c, MediaCmd::Join { .. })).count();
        let mut st = State::new("me", true);
        st.media_out.clear();
        st.apply(cluster("RM"), 0.0);
        assert_eq!(joins(&mut st), 1);
        st.apply_media(MediaEvent::Joined("RM".into()), 1.0);

        // LiveKit ends the call by itself; gaia still has us at the table
        st.apply_media(MediaEvent::Left, 10.0);
        assert!(st.call.want.is_none() && crate::meeting::visible(&st), "the dock stays up while we get back in");
        assert!(st.is_active());
        st.update(0.0, 11.0);
        assert_eq!(joins(&mut st), 0, "not at once");
        st.update(0.0, 12.0);
        assert_eq!(joins(&mut st), 1, "two seconds later");
        // the join fails: back off longer
        st.apply_media(MediaEvent::Left, 12.5);
        st.update(0.0, 15.0);
        assert_eq!(joins(&mut st), 0);
        st.update(0.0, 16.5);
        assert_eq!(joins(&mut st), 1, "four seconds later");
        st.apply_media(MediaEvent::Joined("RM".into()), 17.0);

        // walking out and back in also joins again, even into the same room
        st.apply_media(MediaEvent::Left, 20.0);
        st.apply(Net::Cluster(None), 20.5);
        assert!(st.call.rejoin_at.is_none() && st.call.drops == 0);
        st.apply(cluster("RM"), 21.0);
        assert_eq!(joins(&mut st), 1);

        // the old room closing for a switch is not a drop
        st.apply_media(MediaEvent::Joined("RM".into()), 22.0);
        st.apply(cluster("RM2"), 23.0);
        st.apply_media(MediaEvent::Left, 23.1);
        assert_eq!(st.call.want.as_deref(), Some("RM2"));
        assert!(st.call.rejoin_at.is_none());

        // leaving on purpose is not one either
        st.apply_media(MediaEvent::Joined("RM2".into()), 24.0);
        st.leave_meeting();
        st.apply_media(MediaEvent::Left, 24.5);
        assert!(st.call.rejoin_at.is_none());
    }

    /// In a call in the area "m" at tile (1,1), with our desk in the area "d" at (7,7).
    fn in_a_call_away_from_the_desk() -> State {
        let zone = |id: &str, i: f32| crate::world::Zone { id: id.into(), x: i * T, y: i * T, sx: 1.5 * T / 1.1, sy: 1.5 * T / 1.1, meeting: true, name: None };
        let mut st = open_floor((1.5 * T, 1.5 * T));
        st.desk_at_start = false;
        st.world.zones = vec![zone("d", 7.5), zone("m", 1.5)];
        st.apply(Net::Desks { definition: "R1".into(), desks: vec![("d1".into(), 7.5 * T, 7.5 * T)] }, 0.0);
        st.apply(Net::DeskOwners(vec![Desk { room: "R1".into(), desk: "d1".into(), owner: "me".into() }]), 0.0);
        st.update(0.0, 0.0);
        st.call.want = Some("RM".into());
        st.apply_media(MediaEvent::Joined("RM".into()), 0.0);
        st.media_out.clear();
        st
    }

    fn put(st: &mut State, id: &str, i: f32, j: f32) {
        st.users.insert(id.into(), Avatar { id: id.into(), x: i * T, y: j * T, tx: i * T, ty: j * T, ..Default::default() });
    }

    #[test]
    fn walks_to_the_middle_of_our_table() {
        let mut st = in_a_call_away_from_the_desk();
        st.leave_meeting();
        st.desks.insert("d1".into(), (6.3 * T, 6.3 * T)); // the desk's own spot: the area's top left corner
        st.go_to_desk(0.0);
        assert_eq!(st.path_goal, (7.5 * T, 7.5 * T));
        // someone stands in the middle: beside them
        put(&mut st, "ana", 7.5, 7.5);
        st.go_to_desk(0.0);
        let d = (st.path_goal.0 - 7.5 * T).hypot(st.path_goal.1 - 7.5 * T);
        assert!((APART..1.1 * APART).contains(&d), "{d}");
    }

    #[test]
    fn joining_someone_stops_beside_them() {
        use crate::directory::{join_target, zone_key};
        let mut st = in_a_call_away_from_the_desk();
        let near = |p: (f32, f32), i: f32, j: f32| (p.0 - i * T).hypot(p.1 - j * T);
        // in the open: on our side of them
        st.world.walls.clear();
        put(&mut st, "kury", 4.5, 1.5);
        let (p, _) = join_target(&st, "kury").unwrap();
        assert!((APART..1.1 * APART).contains(&near(p, 4.5, 1.5)) && p.0 < 4.5 * T, "{p:?}");
        // a wall on that side: not behind it
        st.world.walls.insert((4, 1), 8); // west
        let (p, _) = join_target(&st, "kury").unwrap();
        assert!(near(p, 4.5, 1.5) >= APART && p.0 > 4.0 * T, "{p:?}");
        // in a meeting area, near its edge: inside the area, next to them and clear of the others
        put(&mut st, "ana", 6.2, 7.5);
        put(&mut st, "bo", 6.8, 7.0);
        let (p, _) = join_target(&st, "ana").unwrap();
        assert_eq!(st.world.zone_at(p.0, p.1).map(|z| z.id.as_str()), Some("d"));
        assert!((APART..2.1 * APART).contains(&near(p, 6.2, 7.5)) && near(p, 6.8, 7.0) >= APART, "{p:?}");
        // joining the meeting itself: its middle, unless someone is there
        assert_eq!(join_target(&st, &zone_key("d")).unwrap().0, (7.5 * T, 7.5 * T));
        put(&mut st, "bo", 7.5, 7.5);
        assert!(near(join_target(&st, &zone_key("d")).unwrap().0, 7.5, 7.5) >= APART);
        // a click on an avatar on the map, too
        st.leave_meeting();
        st.click_map(7.5 * T + 10.0, 7.5 * T, false, 0.0);
        assert!(near(st.path_goal, 7.5, 7.5) >= APART);
    }

    #[test]
    fn joining_a_packed_meeting_still_ends_inside_it() {
        use crate::directory::{join_target, zone_key};
        let mut st = in_a_call_away_from_the_desk();
        let gap = |st: &State, p: (f32, f32)| st.users.values().filter(|u| u.id != "me").map(|u| (u.x - p.0).hypot(u.y - p.1)).fold(f32::MAX, f32::min);
        let inside = |st: &State, p: (f32, f32)| st.world.zone_at(p.0, p.1).is_some_and(|z| z.id == "d");
        // people all over the area (6..9 tiles) but for its bottom right corner, far from the one we join
        let steps = || (0..7).flat_map(|i| (0..7).map(move |j| (i, j)));
        for (i, j) in steps().filter(|&(i, j)| i < 5 || j < 5) {
            put(&mut st, &format!("u{i}{j}"), 6.1 + i as f32 * 0.45, 6.1 + j as f32 * 0.45);
        }
        let (p, _) = join_target(&st, "u00").unwrap();
        assert!(inside(&st, p) && gap(&st, p) >= APART, "{p:?} {}", gap(&st, p));
        // not even that corner: inside all the same, between people and not on top of one
        for (i, j) in steps() {
            put(&mut st, &format!("u{i}{j}"), 6.1 + i as f32 * 0.45, 6.1 + j as f32 * 0.45);
        }
        for key in ["u00".to_string(), zone_key("d")] {
            let (p, _) = join_target(&st, &key).unwrap();
            assert!(inside(&st, p) && gap(&st, p) > 50.0, "{p:?} {}", gap(&st, p));
        }
    }

    #[test]
    fn a_call_in_the_hallway_can_be_left_and_joined_again() {
        use crate::meeting::{Ctl, Hit};
        use crate::proto::{ClusterInfo, LkToken};
        let mut st = open_floor((4.5 * T, 1.5 * T));
        st.desk_at_start = false;
        put(&mut st, "kury", 5.1, 1.5);
        st.update(0.0, 0.0);
        let call = || Net::Cluster(Some(ClusterInfo {
            id: "c".into(),
            conversation_id: "conv".into(),
            users: vec![("me".into(), "Me".into()), ("kury".into(), "Kury".into())],
            token: Some(LkToken { token: "t".into(), api_host: "lk.example".into(), room_id: "RM".into() }),
            unsupported: None,
        }));
        let joins = |st: &mut State| st.media_out.drain(..).filter(|c| matches!(c, MediaCmd::Join { .. })).count();
        st.apply(call(), 1.0);
        assert_eq!(joins(&mut st), 1, "gaia says there is a call: no meeting area needed");
        st.apply_media(MediaEvent::Joined("RM".into()), 1.5);
        st.dock_press(Hit::Ctl(Ctl::Leave), 2.0);
        st.apply_media(MediaEvent::Left, 2.1);
        assert!(st.path.is_some(), "walks away from them");
        st.apply(call(), 2.2);
        assert_eq!(joins(&mut st), 0, "still next to them: stays out");
        st.apply(Net::Cluster(None), 4.0);
        st.apply(call(), 9.0);
        assert_eq!(joins(&mut st), 1, "back again");
    }

    #[test]
    fn leaving_walks_to_the_desk_or_to_a_free_spot_near_it() {
        use crate::meeting::{Ctl, Hit};
        let leave = |st: &mut State| {
            st.dock_press(Hit::Ctl(Ctl::Leave), 1.0);
            assert!(st.confirm_leave.is_none(), "the button does not ask");
            assert_eq!(st.media_out.iter().filter(|c| matches!(c, MediaCmd::Leave)).count(), 1);
            st.apply_media(MediaEvent::Left, 1.0);
        };
        let mut st = in_a_call_away_from_the_desk();
        put(&mut st, "kury", 1.5, 2.5); // in the meeting we leave
        leave(&mut st);
        assert_eq!(st.path_goal, (7.5 * T, 7.5 * T));
        for k in 0..600 {
            st.update(0.016, 1.0 + k as f64 * 0.016);
        }
        assert_eq!(st.cur_zone_id.as_deref(), Some("d"), "it gets there");

        // someone in the desk's area, though not on its spot: the closest tile outside it
        let mut st = in_a_call_away_from_the_desk();
        put(&mut st, "ana", 8.5, 8.5);
        leave(&mut st);
        let g = st.path_goal;
        assert!(st.path.is_some() && st.world.zone_at(g.0, g.1).is_none(), "{g:?}");
        assert!((g.0 - 7.5 * T).hypot(g.1 - 7.5 * T) < 2.1 * T, "{g:?}");
        // that spot is taken as well: another one
        let mut st = in_a_call_away_from_the_desk();
        put(&mut st, "ana", 8.5, 8.5);
        put(&mut st, "bo", g.0 / T, g.1 / T);
        leave(&mut st);
        assert!(st.path.is_some() && (st.path_goal.0 - g.0).hypot(st.path_goal.1 - g.1) >= 1.5 * T);

        // no desk here: out of the occupied area
        let mut st = in_a_call_away_from_the_desk();
        st.desks.clear();
        put(&mut st, "kury", 1.5, 2.5);
        leave(&mut st);
        assert!(st.path.is_some() && st.world.zone_at(st.path_goal.0, st.path_goal.1).is_none());
    }

    #[test]
    fn esc_makes_the_meeting_small_then_asks_to_leave() {
        let mut st = in_a_call_away_from_the_desk();
        st.dock.full = true;
        st.escape(0.0);
        assert!(!st.dock.full && st.confirm_leave.is_none(), "small first");
        st.escape(0.0);
        assert_eq!(st.confirm_leave, Some(LeaveAsk::ToDesk));
        st.escape(0.0);
        assert!(st.confirm_leave.is_none() && st.call.joined.is_some() && st.media_out.is_empty(), "esc again: stay");
        st.escape(0.0);
        st.leave_choice(true, 0.0); // enter
        assert!(st.media_out.iter().any(|c| matches!(c, MediaCmd::Leave)));
        assert_eq!(st.path_goal, (7.5 * T, 7.5 * T));

        // not in a meeting: nothing to ask
        let mut st = State::new("me", true);
        st.escape(0.0);
        assert!(st.confirm_leave.is_none());
    }

    #[test]
    fn walking_back_into_a_meeting_we_left_joins_it_again() {
        use crate::proto::{ClusterInfo, LkToken};
        let zone = |id: &str, x: f32| crate::world::Zone { id: id.into(), x: x * T, y: 6.5 * T, sx: T, sy: T, meeting: true, name: None };
        let mut st = open_floor((6.5 * T, 6.5 * T));
        st.world.zones = vec![zone("a", 6.5), zone("b", 20.5)];
        // gaia sends the meeting without a token; the token comes over REST, with the same room on every visit
        let meet = |st: &mut State, now: f64| {
            st.apply(Net::Cluster(Some(ClusterInfo {
                id: "c".into(),
                conversation_id: "conv".into(),
                users: ["me", "kury"].iter().map(|u| (u.to_string(), u.to_string())).collect(),
                token: None,
                unsupported: None,
            })), now);
            st.apply(Net::ClusterToken { conversation_id: "conv".into(), token: LkToken { token: "t".into(), api_host: "lk.example".into(), room_id: "RM".into() } }, now);
            st.media_out.drain(..).filter(|c| matches!(c, MediaCmd::Join { .. })).count()
        };
        st.update(0.0, 1.0);
        assert_eq!(st.cur_zone_id.as_deref(), Some("a"));
        assert_eq!(meet(&mut st, 1.0), 1);
        st.apply_media(MediaEvent::Joined("RM".into()), 1.5);

        // Leave, still standing there: stays out
        st.leave_meeting();
        st.apply_media(MediaEvent::Left, 2.0);
        st.update(0.0, 2.0);
        assert_eq!(st.cur_zone_id, None);
        assert_eq!(meet(&mut st, 2.5), 0);

        // over to another area with no call in it, and back
        for (x, now) in [(20.5, 3.0), (6.5, 4.0)] {
            let me = st.users.get_mut("me").unwrap();
            (me.x, me.tx) = (x * T, x * T);
            st.update(0.0, now);
            st.apply(Net::Cluster(None), now);
        }
        assert_eq!(st.cur_zone_id.as_deref(), Some("a"));
        assert_eq!(meet(&mut st, 5.0), 1);
    }

    #[test]
    fn a_call_everyone_else_left_is_closed() {
        use crate::proto::{ClusterInfo, LkToken};
        let cluster = |users: &[&str]| Net::Cluster(Some(ClusterInfo {
            id: "c".into(),
            conversation_id: "conv".into(),
            users: users.iter().map(|u| (u.to_string(), u.to_string())).collect(),
            token: Some(LkToken { token: "t".into(), api_host: "lk.example".into(), room_id: "RM".into() }),
            unsupported: None,
        }));
        let count = |st: &mut State, f: fn(&MediaCmd) -> bool| st.media_out.drain(..).filter(|c| f(c)).count();
        let joins = |c: &MediaCmd| matches!(c, MediaCmd::Join { .. });
        let leaves = |c: &MediaCmd| matches!(c, MediaCmd::Leave);
        let peer = || vec![("kury".to_string(), "Kury".to_string())];

        // alone from the start (we sat down in an empty meeting area): stay
        let mut st = State::new("me", true);
        st.apply(cluster(&["me"]), 0.0);
        st.apply_media(MediaEvent::Joined("RM".into()), 0.5);
        st.apply_media(MediaEvent::Peers(vec![]), 0.5);
        st.media_out.clear();
        st.update(0.0, 100.0);
        assert_eq!(count(&mut st, leaves), 0);

        // someone visits and goes; gaia says nothing
        let mut st = State::new("me", true);
        st.apply(cluster(&["me", "kury"]), 0.0);
        st.apply_media(MediaEvent::Joined("RM".into()), 0.5);
        st.apply_media(MediaEvent::Peers(peer()), 0.6);
        st.apply_media(MediaEvent::Peers(vec![]), 10.0);
        assert!(st.is_active());
        st.media_out.clear();
        st.update(0.0, 25.0);
        assert_eq!(count(&mut st, leaves), 0, "not before the grace period");
        // they come back in time: the timer stops
        st.apply_media(MediaEvent::Peers(peer()), 26.0);
        st.update(0.0, 40.0);
        assert_eq!(count(&mut st, leaves), 0);
        st.apply_media(MediaEvent::Peers(vec![]), 50.0);
        st.update(0.0, 70.0);
        assert_eq!(count(&mut st, leaves), 1, "twenty seconds alone");
        st.apply_media(MediaEvent::Left, 70.1);
        assert!(st.call.rejoin_at.is_none(), "not a drop");
        assert!(!crate::meeting::visible(&st));

        // the same stale meeting again: stays closed
        st.apply(cluster(&["me"]), 80.0);
        assert_eq!(count(&mut st, joins), 0);
        // gaia shows someone with us again: back in
        st.apply(cluster(&["me", "ana"]), 90.0);
        assert_eq!(count(&mut st, joins), 1);
    }

    #[test]
    fn the_hand_goes_up_and_down_only_in_a_call() {
        let mut st = State::new("me", true);
        st.media_out.clear();
        st.toggle_hand(0.0);
        assert!(st.call.hand.is_none() && st.media_out.is_empty());
        st.apply_media(MediaEvent::Joined("RM".into()), 0.0);
        st.toggle_hand(0.0);
        assert!(st.call.hand.is_some_and(|t| t > 1_700_000_000_000));
        assert!(matches!(st.media_out.last(), Some(MediaCmd::Hand(Some(_)))));
        st.toggle_hand(0.0);
        assert!(matches!(st.media_out.last(), Some(MediaCmd::Hand(None))));
        st.toggle_hand(0.0);
        assert_eq!(st.sounds.iter().filter(|s| **s == crate::sound::Sound::RaiseHand).count(), 2, "a chime per raise, none for lowering");
        st.sounds.clear();
        st.apply_media(MediaEvent::Hands(vec!["ana".into()]), 0.0);
        assert_eq!(st.sounds, [crate::sound::Sound::RaiseHand], "ana raised hers");
        let order = |st: &State| crate::meeting::tiles(st).iter().map(|t| (t.id.clone(), t.hand)).collect::<Vec<_>>();
        st.call.peers = Some(vec![("ana".into(), "Ana".into()), ("bo".into(), "Bo".into()), ("cy".into(), "Cy".into())]);
        let mine = st.call.hand.unwrap();
        assert!(st.call.hands["ana"] >= mine, "ana's hand was noticed after ours went up");
        st.call.hands.insert("ana".into(), mine + 5);
        st.apply_media(MediaEvent::Hands(vec!["ana".into(), "bo".into()]), 0.0);
        assert_eq!(st.call.hands["ana"], mine + 5, "a hand already up keeps its time");
        st.call.hands.insert("bo".into(), mine - 5);
        assert_eq!(order(&st), [("self".into(), Some(2)), ("ana".into(), Some(3)), ("bo".into(), Some(1)), ("cy".into(), None)]);
        st.apply_media(MediaEvent::Hands(vec!["ana".into()]), 0.0);
        assert_eq!(order(&st)[1..3], [("ana".into(), Some(2)), ("bo".into(), None)], "bo lowered: ana moves up");
        st.call.peers = None;
        st.sounds.clear();
        st.apply_media(MediaEvent::Hands(vec![]), 0.0);
        assert!(st.sounds.is_empty(), "no chime when a hand goes down");
        st.apply_media(MediaEvent::Speakers(vec!["ana".into()]), 0.0);
        assert!(st.call.hand.is_some(), "someone else talking keeps our hand up");
        st.apply_media(MediaEvent::Speakers(vec!["me".into()]), 10.0);
        st.update(0.0, 10.5);
        assert!(st.call.hand.is_some(), "half a second is not enough");
        st.apply_media(MediaEvent::Speakers(vec![]), 10.6);
        st.apply_media(MediaEvent::Speakers(vec!["me".into()]), 10.8);
        st.update(0.0, 11.5);
        assert!(st.call.hand.is_some(), "a pause starts the second again");
        assert!(st.is_active(), "keeps ticking so the second is noticed");
        st.update(0.0, 11.9);
        assert!(st.call.hand.is_none() && matches!(st.media_out.last(), Some(MediaCmd::Hand(None))), "a second of speaking lowers it");
        st.toggle_hand(0.0);
        st.apply_media(MediaEvent::HandSetBy { from: "ana".into(), raised: false }, 0.0);
        assert!(st.call.hand.is_none() && matches!(st.media_out.last(), Some(MediaCmd::Hand(None))), "ana lowered it for us");
        st.dock_press(Hit::TileBtn("ana".into(), TileBtn::LowerHand), 0.0);
        assert!(matches!(st.media_out.last(), Some(MediaCmd::LowerHand(id)) if id == "ana"));
        st.toggle_hand(0.0);
        st.apply_media(MediaEvent::Left, 0.0);
        assert!(st.call.hand.is_none() && st.call.hands.is_empty(), "leaving the call lowers the hand");
    }
}
