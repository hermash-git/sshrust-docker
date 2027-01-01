//! Vue d'ensemble : ce qui demande l'attention, chiffres clés du serveur, plus gros
//! consommateurs, place à récupérer et activité en direct (`GET /events`).

use std::collections::VecDeque;

use roselet_plugin_sdk::api::{
    ButtonStyle, Icon, Request, TabItem, TextStyle, Tone, UiEvent, View,
};
use roselet_plugin_sdk::view::{row, text};
use serde_json::{Value, json};

use crate::browse::LABEL;
use crate::containers::{Health, memory_text};
use crate::resources::{Panel, encode, grid, lines};
use crate::{Container, DockerPlugin, Tab, action, caption, is_safe_name, short, size};

/// Activité demandée à l'ouverture : les dernières 24 heures, puis la suite en direct.
const PAST: i64 = 86_400;
/// Événements gardés, et dessinés.
const MAX_EVENTS: usize = 300;
const MAX_SHOWN: usize = 25;
/// Un événement fait quelques kilo-octets (étiquettes comprises) : au-delà, il est abandonné.
const MAX_LINE: usize = 64 * 1024;
const MAX_PROBLEMS: usize = 6;
const TOP: usize = 5;
/// Valeurs gardées pour chaque courbe.
const HISTORY: usize = 60;
/// Événements demandés. Les contrôles de santé en produisent sans arrêt (`exec_*`) : le tri
/// est fait par Docker. `health_status` y couvre aussi `health_status: unhealthy`.
const ACTIONS: [&str; 15] = [
    "create",
    "start",
    "die",
    "oom",
    "pause",
    "unpause",
    "destroy",
    "rename",
    "health_status",
    "pull",
    "delete",
    "tag",
    "untag",
    "load",
    "prune",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Machine {
    cpus: u64,
    memory: u64,
}

/// Place prise, et celle que Docker peut rendre.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Use {
    total: u64,
    free: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Disk {
    images: Use,
    containers: Use,
    volumes: Use,
    cache: Use,
}

impl Disk {
    fn parts(&self) -> [Use; 4] {
        [self.images, self.containers, self.volumes, self.cache]
    }

    fn total(&self) -> u64 {
        self.parts().iter().map(|u| u.total).sum()
    }

    fn free(&self) -> u64 {
        self.parts().iter().map(|u| u.free).sum()
    }
}

/// `/system/df` : forme récente (totaux donnés par Docker) ou ancienne (listes à additionner).
fn disk(json: &Value) -> Disk {
    let recent = |key: &str| {
        let part = json[key].as_object()?;
        let number = |key| part.get(key).and_then(Value::as_u64).unwrap_or(0);
        Some(Use {
            total: number("TotalSize"),
            free: number("Reclaimable"),
        })
    };
    // Une taille inconnue vaut -1 : elle n'est pas comptée.
    let bytes = |v: &Value| v.as_u64().unwrap_or(0);
    let sum = |key: &str, read: &dyn Fn(&Value) -> (u64, bool)| {
        let mut out = Use::default();
        for item in json[key].as_array().into_iter().flatten() {
            let (size, free) = read(item);
            out.total += size;
            if free {
                out.free += size;
            }
        }
        out
    };
    Disk {
        images: recent("ImageUsage").unwrap_or_else(|| {
            let mut images = sum("Images", &|i| {
                let own = bytes(&i["Size"]).saturating_sub(bytes(&i["SharedSize"]));
                (own, i["Containers"].as_i64() == Some(0))
            });
            // Les couches partagées ne comptent qu'une fois dans ce total.
            images.total = json["LayersSize"].as_u64().unwrap_or(images.total);
            images
        }),
        containers: recent("ContainerUsage").unwrap_or_else(|| {
            sum("Containers", &|c| {
                let up = matches!(
                    c["State"].as_str(),
                    Some("running" | "paused" | "restarting")
                );
                (bytes(&c["SizeRw"]), !up)
            })
        }),
        volumes: recent("VolumeUsage").unwrap_or_else(|| {
            sum("Volumes", &|v| {
                let usage = &v["UsageData"];
                (bytes(&usage["Size"]), usage["RefCount"].as_i64() == Some(0))
            })
        }),
        cache: recent("BuildCacheUsage").unwrap_or_else(|| {
            let mut cache = sum("BuildCache", &|c| {
                let shared = c["Shared"].as_bool() == Some(true);
                (if shared { 0 } else { bytes(&c["Size"]) }, false)
            });
            cache.free = crate::images::build_cache(json);
            cache
        }),
    }
}

/// Ce qui s'est passé ; la phrase est écrite au moment du dessin.
#[derive(Debug, Clone, PartialEq, Eq)]
enum What {
    Created,
    Started,
    /// Code de sortie.
    Stopped(i64),
    OutOfMemory,
    Paused,
    Resumed,
    Removed,
    /// Ancien nom.
    Renamed(String),
    Healthy,
    Unhealthy,
    Downloaded,
    Loaded,
    Tagged,
    Untagged,
    /// Octets libérés.
    Pruned(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Container,
    Image,
    Volume,
    Network,
    Builder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    /// Ne change jamais : une ligne arrivée entre le dessin et le clic ne décale rien.
    seq: u64,
    time: i64,
    kind: Kind,
    name: String,
    /// Conteneur concerné.
    id: Option<String>,
    what: What,
}

/// Une ligne de `/events` ; `None` = rien à montrer.
fn entry(json: &Value) -> Option<Entry> {
    let kind = match json["Type"].as_str()? {
        "container" => Kind::Container,
        "image" => Kind::Image,
        "volume" => Kind::Volume,
        "network" => Kind::Network,
        "builder" => Kind::Builder,
        _ => return None,
    };
    let actor = &json["Actor"];
    let about = &actor["Attributes"];
    // Conteneur temporaire de « Parcourir ».
    if about.get(LABEL).is_some() {
        return None;
    }
    let id = actor["ID"].as_str().unwrap_or_default();
    let what = match (kind, json["Action"].as_str()?) {
        (Kind::Container, "start") => What::Started,
        (Kind::Container, "die") => What::Stopped(
            about["exitCode"]
                .as_str()
                .and_then(|c| c.parse().ok())
                .unwrap_or(0),
        ),
        (Kind::Container, "oom") => What::OutOfMemory,
        (Kind::Container, "pause") => What::Paused,
        (Kind::Container, "unpause") => What::Resumed,
        (Kind::Container, "rename") => What::Renamed(
            about["oldName"]
                .as_str()
                .unwrap_or_default()
                .trim_start_matches('/')
                .to_owned(),
        ),
        (Kind::Container, "health_status: healthy") => What::Healthy,
        (Kind::Container, "health_status: unhealthy") => What::Unhealthy,
        // Aussi émis pour chaque image tirée ou construite : « téléchargée » suffit.
        (Kind::Image, "create") => return None,
        (Kind::Image, "pull") => What::Downloaded,
        (Kind::Image, "load") => What::Loaded,
        (Kind::Image, "tag") => What::Tagged,
        (Kind::Image, "untag") => What::Untagged,
        (Kind::Image, "delete") => What::Removed,
        (_, "create") => What::Created,
        (_, "destroy") => What::Removed,
        (_, "prune") => What::Pruned(
            about["reclaimed"]
                .as_str()
                .and_then(|b| b.parse().ok())
                .unwrap_or(0),
        ),
        _ => return None,
    };
    let name = match kind {
        // Une image qui a encore un nom est désignée par lui.
        Kind::Image if !id.starts_with("sha256:") => id,
        Kind::Volume => id,
        _ => about["name"].as_str().unwrap_or(id),
    };
    let anonymous = name.starts_with("sha256:")
        || (name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()));
    let name = if anonymous { short(name) } else { name };
    Some(Entry {
        seq: 0,
        time: json["time"].as_i64().unwrap_or(0),
        kind,
        name: name.chars().take(200).collect(),
        id: (kind == Kind::Container && is_safe_name(id)).then(|| id.to_owned()),
        what,
    })
}

#[derive(Debug, Default)]
pub(crate) struct Overview {
    machine: Option<Machine>,
    disk: Option<Disk>,
    /// Docker n'a pas pu calculer la place : pas redemandé sans un clic.
    disk_failed: bool,
    /// Processeur et mémoire de tous les conteneurs, en dixièmes de pour cent du serveur.
    cpu: Vec<u32>,
    memory: Vec<u32>,
    /// Classement choisi ; sinon la mémoire, ou le processeur si elle n'est pas mesurée.
    by_cpu: Option<bool>,
    /// Le plus récent d'abord.
    events: VecDeque<Entry>,
    /// Activité d'un suivi précédent : gardée à l'écran jusqu'au premier événement du nouveau,
    /// sinon un conteneur tué par manque de mémoire disparaîtrait des problèmes entre-temps.
    stale: bool,
    line: String,
    /// Flux Roselet qui porte l'activité.
    stream: Option<String>,
    /// Suivi arrêté : jamais relancé sans un geste de l'utilisateur, sinon Roselet se
    /// reconnecterait en boucle.
    ended: Option<String>,
}

impl Overview {
    /// Ajoute les événements complets ; dit si l'un d'eux est à montrer, et si un conteneur a
    /// changé d'état.
    fn feed(&mut self, data: &str, seq: &mut u64) -> (bool, bool) {
        let (mut changed, mut state) = (false, false);
        for part in data.split_inclusive('\n') {
            self.line.push_str(part);
            if !part.ends_with('\n') {
                if self.line.len() > MAX_LINE {
                    self.line.clear();
                }
                continue;
            }
            let line = std::mem::take(&mut self.line);
            let json = serde_json::from_str(&line).unwrap_or(Value::Null);
            if let Some(mut entry) = entry(&json) {
                if std::mem::take(&mut self.stale) {
                    self.events.clear();
                }
                *seq += 1;
                entry.seq = *seq;
                state |= matches!(
                    entry.what,
                    What::Started | What::Stopped(_) | What::Healthy | What::Unhealthy
                );
                self.events.push_front(entry);
                changed = true;
            }
        }
        self.events.truncate(MAX_EVENTS);
        (changed, state)
    }

    /// Ce conteneur a dépassé sa mémoire depuis son dernier démarrage connu.
    fn out_of_memory(&self, id: &str) -> bool {
        self.events
            .iter()
            .filter(|e| e.id.as_deref() == Some(id))
            .find(|e| matches!(e.what, What::OutOfMemory | What::Started))
            .is_some_and(|e| e.what == What::OutOfMemory)
    }

    /// Repart de zéro : l'onglet a été quitté, les courbes auraient un trou.
    fn forget_live(&mut self) {
        self.cpu.clear();
        self.memory.clear();
        self.ended = None;
    }
}

fn push(curve: &mut Vec<u32>, value: u32) {
    curve.push(value);
    let extra = curve.len().saturating_sub(HISTORY);
    curve.drain(..extra);
}

/// Part de `total` en dixièmes de pour cent.
fn share(part: u64, total: u64) -> u32 {
    part.saturating_mul(1000)
        .checked_div(total)
        .unwrap_or(0)
        .min(1000) as u32
}

/// Le ton suit la charge ; le nombre est toujours écrit à côté.
fn load_tone(tenths: u32) -> Tone {
    match tenths {
        900.. => Tone::Error,
        750.. => Tone::Warning,
        _ => Tone::Neutral,
    }
}

impl DockerPlugin {
    /// Lecture de l'onglet, à l'ouverture puis à chaque tour de la minuterie : la machine et la
    /// place ne sont lues qu'une fois (le calcul de la place peut être long).
    pub(crate) fn refresh_overview(&mut self) -> Vec<Request> {
        let mut requests: Vec<Request> = self
            .call("list", "GET", "/containers/json?all=1".into())
            .into_iter()
            .collect();
        let following = self.overview.stream.is_some() || self.overview.ended.is_some();
        if !following && !self.waiting.contains_key("machine") {
            requests.extend(self.call("machine", "GET", "/info".into()));
        }
        let known = self.overview.disk.is_some() || self.overview.disk_failed;
        if !known && !self.waiting.contains_key("disk") {
            requests.extend(self.call("disk", "GET", "/system/df".into()));
        }
        requests
    }

    /// Bouton « Actualiser » ou page rouverte : la place est recalculée, un suivi arrêté repart.
    pub(crate) fn renew_overview(&mut self) {
        self.overview.disk_failed = false;
        self.overview.disk = None;
        if self.overview.stream.is_none() {
            self.overview.ended = None;
        }
    }

    pub(crate) fn machine_read(&mut self, json: &Value) -> Vec<Request> {
        self.overview.machine = Some(Machine {
            cpus: json["NCPU"].as_u64().unwrap_or(0),
            memory: json["MemTotal"].as_u64().unwrap_or(0),
        });
        let mut requests: Vec<Request> = self.clock_read(json).into_iter().collect();
        if self.tab != Tab::Overview || self.overview.stream.is_some() {
            return requests;
        }
        let Some(host) = self.host else {
            return requests;
        };
        let filters = json!({ "event": ACTIONS }).to_string();
        let mut path = format!("/events?filters={}", encode(&filters));
        if let Some(clock) = &self.stacks.clock {
            path.push_str(&format!("&since={}", clock.now - PAST));
        }
        let id = self.next_id("events");
        self.overview.stream = Some(id.clone());
        self.overview.stale = true;
        self.overview.line.clear();
        requests.push(Request::DockerStream {
            id,
            host,
            path,
            post: false,
        });
        requests
    }

    pub(crate) fn disk_read(&mut self, json: &Value) {
        self.overview.disk = Some(disk(json));
    }

    /// Une lecture de la vue d'ensemble a échoué ; `false` = pas une des siennes.
    pub(crate) fn overview_failed(&mut self, purpose: &str) -> bool {
        match purpose {
            "disk" => self.overview.disk_failed = true,
            "machine" => {
                let reason = self.tr("Docker n'a pas répondu.", "Docker did not answer.");
                self.overview.ended = Some(reason.to_owned());
            }
            _ => return false,
        }
        true
    }

    /// L'onglet est quitté : plus rien n'est suivi.
    pub(crate) fn stop_events(&mut self) -> Option<Request> {
        self.overview.forget_live();
        let id = self.overview.stream.take()?;
        Some(Request::DockerCancel { id })
    }

    /// Morceau d'activité ; `None` = pas pour elle, sinon : demandes, et la page a-t-elle
    /// changé ? Un conteneur qui change d'état fait relire la liste sans attendre la minuterie.
    pub(crate) fn events_data(&mut self, id: &str, data: &str) -> Option<(Vec<Request>, bool)> {
        if self.overview.stream.as_deref() != Some(id) {
            return None;
        }
        let (changed, state) = self.overview.feed(data, &mut self.seq);
        let requests = if state && !self.waiting.contains_key("list") {
            self.keep_error = self.error.is_some();
            self.refresh_overview()
        } else {
            Vec::new()
        };
        Some((requests, changed))
    }

    pub(crate) fn events_ended(&mut self, id: &str, error: Option<&str>) -> bool {
        if self.overview.stream.as_deref() != Some(id) {
            return false;
        }
        self.overview.stream = None;
        self.overview.ended = Some(match error {
            Some(reason) => reason.to_owned(),
            None => self
                .tr("Docker a fermé le suivi.", "Docker closed the feed.")
                .to_owned(),
        });
        true
    }

    /// Fin d'un relevé : charge de tous les conteneurs, pour les courbes.
    pub(crate) fn overview_round(&mut self) {
        let Some(machine) = self.overview.machine else {
            return;
        };
        let (mut cpu, mut memory, mut ready) = (0u64, None, false);
        for sample in self
            .real_containers()
            .filter_map(|c| self.list.sample(&c.id))
        {
            if let Some(last) = sample.cpu.last() {
                cpu += u64::from(*last);
                ready = true;
            }
            if let Some(used) = sample.memory {
                *memory.get_or_insert(0) += used;
            }
        }
        // Le processeur ne se connaît qu'au deuxième relevé.
        if ready {
            // 1 000 dixièmes par cœur.
            push(&mut self.overview.cpu, share(cpu, machine.cpus * 1000));
        }
        if let Some(memory) = memory {
            push(&mut self.overview.memory, share(memory, machine.memory));
        }
    }

    /// Des relevés sont arrivés, tous sans la mémoire : le noyau du serveur ne la compte pas.
    fn memory_missing(&self) -> bool {
        let mut samples = self
            .real_containers()
            .filter_map(|c| self.list.sample(&c.id))
            .peekable();
        samples.peek().is_some() && samples.all(|s| s.memory.is_none())
    }

    /// Au moins une mémoire vient de la liste des processus.
    fn memory_estimated(&self) -> bool {
        self.real_containers()
            .filter_map(|c| self.list.sample(&c.id))
            .any(|s| s.estimated)
    }

    /// Événements de la page ; `None` = pas pour elle.
    pub(crate) fn overview_ui(&mut self, event: &UiEvent) -> Option<Vec<Request>> {
        if self.tab != Tab::Overview {
            return None;
        }
        match event {
            UiEvent::Select { id, value } if id == "top-by" => {
                self.overview.by_cpu = Some(value == "cpu");
                Some(Vec::new())
            }
            UiEvent::Row { id, row } if id == "top" => Some(self.go_to_container(row)),
            UiEvent::Row { id, row } if id == "activity" => {
                let container = self
                    .overview
                    .events
                    .iter()
                    .find(|e| e.seq.to_string() == *row)
                    .and_then(|e| e.id.clone());
                Some(container.map_or_else(Vec::new, |id| self.go_to_container(&id)))
            }
            UiEvent::Click { id } => match id.as_str() {
                "go-problems" => {
                    self.list.show_problems();
                    Some(self.open_tab(Tab::Containers))
                }
                "go-stopped" => {
                    self.list.show_stopped();
                    Some(self.open_tab(Tab::Containers))
                }
                "go-images" => Some(self.go_to_cleanup(Tab::Images)),
                "go-volumes" => Some(self.go_to_cleanup(Tab::Volumes)),
                "events-again" => {
                    self.overview.ended = None;
                    Some(self.refresh())
                }
                _ => {
                    let container = id.strip_prefix("go:")?.to_owned();
                    Some(self.go_to_container(&container))
                }
            },
            _ => None,
        }
    }

    /// Fiche d'un conteneur de la liste (il a pu disparaître depuis l'événement).
    fn go_to_container(&mut self, id: &str) -> Vec<Request> {
        if self.container(id).is_none() {
            self.notice = Some(
                self.tr("Ce conteneur n'existe plus.", "This container is gone.")
                    .into(),
            );
            return Vec::new();
        }
        self.form = None;
        let mut requests = self.open_tab(Tab::Containers);
        requests.extend(self.open_container(id.to_owned()));
        requests
    }

    /// Le nettoyage se fait dans l'onglet concerné : noms à relire, puis confirmation.
    fn go_to_cleanup(&mut self, tab: Tab) -> Vec<Request> {
        let mut requests = self.open_tab(tab);
        self.res.panel = Some(Panel::Clean);
        if tab == Tab::Images {
            requests.extend(self.read_build_cache());
        }
        requests
    }

    // --- Affichage ---

    pub(crate) fn overview_view(&self) -> Vec<View> {
        if self.containers.is_empty() && self.waiting.contains_key("list") {
            return vec![caption(self.tr("Chargement…", "Loading…"))];
        }
        vec![
            self.attention_view(),
            row(self.figures()),
            View::Split {
                main: vec![self.top_view(), self.free_view()],
                side: vec![self.activity_view()],
            },
        ]
    }

    /// Problèmes de la liste, et conteneurs tués par manque de mémoire (code 137, que rien ne
    /// distingue d'un arrêt demandé sans l'activité).
    fn problems(&self) -> Vec<(&Container, bool)> {
        let mut found: Vec<(&Container, bool)> = self
            .real_containers()
            .map(|c| {
                let killed =
                    !c.is_up() && c.exit_code() == Some(137) && self.overview.out_of_memory(&c.id);
                (c, killed)
            })
            .filter(|(c, killed)| *killed || c.has_problem())
            .collect();
        // Un conteneur défaillant tourne encore : c'est lui qui se remarque le moins.
        found.sort_by_key(|(c, _)| (c.health() != Health::Unhealthy, &c.name));
        found
    }

    fn attention_view(&self) -> View {
        let problems = self.problems();
        let count = problems.len();
        if count == 0 {
            let up = self
                .real_containers()
                .filter(|c| c.state == "running")
                .count();
            let line = match (up, self.english) {
                (0, false) => "Rien à signaler : aucun conteneur en marche.".to_owned(),
                (0, true) => "Nothing to report: no container is running.".to_owned(),
                (1, false) => "Tout va bien : 1 conteneur en marche.".to_owned(),
                (1, true) => "All good: 1 container running.".to_owned(),
                (n, false) => format!("Tout va bien : {n} conteneurs en marche."),
                (n, true) => format!("All good: {n} containers running."),
            };
            return View::Notice {
                tone: if up == 0 { Tone::Info } else { Tone::Success },
                children: vec![row(vec![
                    View::Icon {
                        icon: Icon::Check,
                        tone: Tone::Success,
                    },
                    text(line, TextStyle::Strong),
                ])],
            };
        }
        let title = match (count, self.english) {
            (1, false) => "1 conteneur à regarder".to_owned(),
            (1, true) => "1 container needs attention".to_owned(),
            (n, false) => format!("{n} conteneurs à regarder"),
            (n, true) => format!("{n} containers need attention"),
        };
        let mut children = vec![row(vec![
            View::Icon {
                icon: Icon::Warning,
                tone: Tone::Error,
            },
            text(title, TextStyle::Strong),
        ])];
        for (c, killed) in problems.iter().take(MAX_PROBLEMS) {
            let (label, tone) = if *killed {
                (
                    self.tr("Mémoire dépassée", "Out of memory").to_owned(),
                    Tone::Error,
                )
            } else {
                self.state_of(c)
            };
            let mut place = self.since(c);
            if !c.project.is_empty() {
                place.push_str(&format!(" · stack {}", c.project));
            }
            children.push(View::Bar {
                start: vec![
                    View::Status { text: label, tone },
                    text(c.name.clone(), TextStyle::Strong),
                    caption(place),
                ],
                end: vec![action(
                    format!("go:{}", c.id),
                    Icon::Log,
                    self.tr("Ouvrir", "Open"),
                    ButtonStyle::Secondary,
                    false,
                )],
            });
        }
        if count > MAX_PROBLEMS {
            children.push(action(
                "go-problems",
                Icon::Warning,
                &if self.english {
                    format!("See all {count}")
                } else {
                    format!("Voir les {count}")
                },
                ButtonStyle::Secondary,
                false,
            ));
        }
        View::Notice {
            tone: Tone::Error,
            children,
        }
    }

    /// Une carte : titre, valeur (et sa courbe), jauge, détail.
    fn figure(
        &self,
        title: &str,
        value: String,
        curve: Option<&[u32]>,
        (tenths, tone): (u32, Tone),
        detail: String,
    ) -> View {
        let mut first = vec![text(value, TextStyle::Title)];
        if let Some(values) = curve.filter(|v| v.len() > 1) {
            first.push(View::Sparkline {
                values: values.to_vec(),
                max: 1000,
                tone,
            });
        }
        View::Card {
            children: vec![
                caption(title),
                row(first),
                View::Meter {
                    value: (tenths / 10) as u8,
                    tone,
                },
                caption(detail),
            ],
        }
    }

    fn figures(&self) -> Vec<View> {
        let unknown = || "—".to_owned();
        let (mut total, mut up, mut paused) = (0u64, 0u64, 0u64);
        for c in self.real_containers() {
            total += 1;
            up += u64::from(c.state == "running");
            paused += u64::from(c.state == "paused");
        }
        let mut detail = vec![self.tr("en marche", "running").to_owned()];
        if paused > 0 {
            detail.push(format!("{paused} {}", self.tr("en pause", "paused")));
        }
        let others = total - up - paused;
        if others > 0 {
            detail.push(match (others, self.english) {
                (1, false) => "1 arrêté".into(),
                (n, false) => format!("{n} arrêtés"),
                (n, true) => format!("{n} stopped"),
            });
        }
        let overview = &self.overview;
        let cpu = overview.cpu.last().copied();
        let memory = overview.memory.last().copied();
        let used: u64 = self
            .real_containers()
            .filter_map(|c| self.list.sample(&c.id))
            .filter_map(|s| s.memory)
            .sum();
        let measured = |value: Option<u32>| value.map_or((0, Tone::Neutral), |v| (v, load_tone(v)));
        let cores = overview.machine.map_or_else(String::new, |m| {
            let cores = match (m.cpus, self.english) {
                (1, false) => "1 cœur".to_owned(),
                (1, true) => "1 core".to_owned(),
                (n, false) => format!("{n} cœurs"),
                (n, true) => format!("{n} cores"),
            };
            format!(
                "{} {cores}",
                self.tr("par les conteneurs, sur", "by containers, of")
            )
        });
        let memory_total = overview.machine.map_or_else(String::new, |m| {
            if self.memory_missing() {
                return self
                    .tr("non mesurée par ce serveur", "not measured by this server")
                    .into();
            }
            let by = if self.memory_estimated() {
                self.tr("estimée, sur", "estimated, of")
            } else {
                self.tr("par les conteneurs, sur", "by containers, of")
            };
            format!("{by} {}", size(m.memory))
        });
        let (disk, gauge, free) = match &overview.disk {
            Some(disk) => (
                size(disk.total()),
                share(disk.free(), disk.total()),
                format!(
                    "{} {}",
                    size(disk.free()),
                    self.tr("récupérables", "reclaimable")
                ),
            ),
            None if overview.disk_failed => (
                unknown(),
                0,
                self.tr("place inconnue", "size unknown").to_owned(),
            ),
            None => (
                unknown(),
                0,
                self.tr("calcul par Docker…", "Docker is computing…")
                    .to_owned(),
            ),
        };
        vec![
            self.figure(
                self.tr("Conteneurs", "Containers"),
                format!("{up} / {total}"),
                None,
                (share(up, total), Tone::Neutral),
                detail.join(" · "),
            ),
            self.figure(
                self.tr("Processeur", "CPU"),
                cpu.map_or_else(unknown, |v| self.percent(v)),
                Some(&overview.cpu),
                measured(cpu),
                cores,
            ),
            self.figure(
                self.tr("Mémoire", "Memory"),
                memory.map_or_else(unknown, |_| size(used)),
                Some(&overview.memory),
                measured(memory),
                memory_total,
            ),
            self.figure(
                self.tr("Disque utilisé par Docker", "Disk used by Docker"),
                disk,
                None,
                (gauge, Tone::Info),
                free,
            ),
        ]
    }

    /// Pourquoi Docker ne donne pas la mémoire, et comment y remédier.
    fn memory_help(&self) -> [View; 3] {
        [
            caption(self.tr(
                "Le noyau de ce serveur ne compte pas la mémoire des conteneurs : Docker ne peut pas la donner. C'est le réglage d'origine d'un Raspberry Pi. Pour l'activer, ajoutez à la fin de l'unique ligne de /boot/firmware/cmdline.txt :",
                "The kernel of this server does not count the memory of containers, so Docker cannot give it. This is the default of a Raspberry Pi. To turn it on, add this at the end of the only line of /boot/firmware/cmdline.txt:",
            )),
            text("cgroup_enable=memory cgroup_memory=1", TextStyle::Mono),
            caption(self.tr("puis redémarrez le serveur.", "then restart the server.")),
        ]
    }

    fn top_view(&self) -> View {
        let missing = self.memory_missing();
        let by_cpu = self.overview.by_cpu.unwrap_or(missing);
        let machine = self
            .overview
            .machine
            .unwrap_or(Machine { cpus: 0, memory: 0 });
        let mut found: Vec<(&Container, u64, String)> = self
            .real_containers()
            .filter_map(|c| {
                let sample = self.list.sample(&c.id)?;
                Some(if by_cpu {
                    let last = *sample.cpu.last()?;
                    (c, u64::from(last), self.percent(last))
                } else {
                    (c, sample.memory?, memory_text(sample))
                })
            })
            .collect();
        found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.name.cmp(&b.0.name)));
        found.truncate(TOP);
        let rows: Vec<(String, Vec<View>)> = found
            .into_iter()
            .map(|(c, value, shown)| {
                let whole = if by_cpu {
                    machine.cpus * 1000
                } else {
                    machine.memory
                };
                let part = share(value, whole);
                (
                    c.id.clone(),
                    vec![
                        text(c.name.clone(), TextStyle::Strong),
                        text(shown, TextStyle::Body),
                        View::Meter {
                            value: (part / 10) as u8,
                            tone: load_tone(part),
                        },
                    ],
                )
            })
            .collect();
        let choice = |id: &str, label: &str| TabItem {
            id: id.into(),
            label: label.into(),
            icon: None,
            count: None,
        };
        let mut children = vec![View::Bar {
            start: vec![
                text(
                    self.tr("Les plus gourmands", "Biggest consumers"),
                    TextStyle::Strong,
                ),
                View::Tabs {
                    id: "top-by".into(),
                    items: vec![
                        choice("memory", self.tr("Mémoire", "Memory")),
                        choice("cpu", self.tr("Processeur", "CPU")),
                    ],
                    selected: if by_cpu { "cpu" } else { "memory" }.into(),
                },
            ],
            end: vec![View::Toggle {
                id: "live".into(),
                label: self.tr("Direct", "Live").into(),
                value: self.list.is_live(),
            }],
        }];
        if missing && !by_cpu {
            children.extend(self.memory_help());
        } else if rows.is_empty() {
            children.push(caption(if self.list.is_live() {
                self.tr("Relevé en cours…", "Measuring…")
            } else {
                self.tr("Relevés en pause.", "Measures are paused.")
            }));
        } else {
            let columns = [
                (self.tr("Conteneur", "Container"), 4),
                (
                    if by_cpu {
                        self.tr("Processeur", "CPU")
                    } else {
                        self.tr("Mémoire", "Memory")
                    },
                    2,
                ),
                (self.tr("Part du serveur", "Share of the server"), 3),
            ];
            children.push(grid("top", &columns, rows));
            if !by_cpu && self.memory_estimated() {
                children.push(caption(self.tr(
                    "≈ : additionnée d'après les processus, donc souvent un peu trop haute.",
                    "≈: added up from the processes, so often a little too high.",
                )));
                children.extend(self.memory_help());
            }
        }
        View::Card { children }
    }

    fn free_view(&self) -> View {
        let mut children = vec![text(
            self.tr("Place à récupérer", "Space to reclaim"),
            TextStyle::Strong,
        )];
        let Some(disk) = &self.overview.disk else {
            children.push(caption(if self.overview.disk_failed {
                self.tr(
                    "Docker n'a pas pu la calculer. « Actualiser » recommence.",
                    "Docker could not compute it. \u{201c}Refresh\u{201d} tries again.",
                )
            } else {
                self.tr(
                    "Calcul par Docker, parfois long…",
                    "Docker is computing, which may take a while…",
                )
            }));
            return View::Card { children };
        };
        let clean = self.tr("Nettoyer…", "Clean up…");
        for (label, bytes, id, button) in [
            (
                self.tr("Images inutilisées", "Unused images"),
                disk.images.free,
                "go-images",
                clean,
            ),
            (
                self.tr("Cache de construction", "Build cache"),
                disk.cache.free,
                "go-images",
                clean,
            ),
            (
                self.tr("Volumes inutilisés", "Unused volumes"),
                disk.volumes.free,
                "go-volumes",
                clean,
            ),
            (
                self.tr("Conteneurs arrêtés", "Stopped containers"),
                disk.containers.free,
                "go-stopped",
                self.tr("Voir", "See"),
            ),
        ] {
            children.push(View::Bar {
                start: vec![text(label, TextStyle::Body)],
                end: vec![
                    text(size(bytes), TextStyle::Strong),
                    View::Action {
                        id: id.into(),
                        icon: if id == "go-stopped" {
                            Icon::Container
                        } else {
                            Icon::Trash
                        },
                        label: button.into(),
                        style: ButtonStyle::Ghost,
                        compact: false,
                        enabled: bytes > 0,
                    },
                ],
            });
        }
        View::Card { children }
    }

    fn activity_view(&self) -> View {
        let overview = &self.overview;
        let state = if overview.stream.is_some() {
            View::Status {
                text: self.tr("En direct", "Live").into(),
                tone: Tone::Success,
            }
        } else if overview.ended.is_some() {
            View::Status {
                text: self.tr("Arrêtée", "Stopped").into(),
                tone: Tone::Warning,
            }
        } else {
            caption("…")
        };
        let mut children = vec![View::Bar {
            start: vec![text(
                self.tr("Activité des dernières 24 h", "Activity, last 24 h"),
                TextStyle::Strong,
            )],
            end: vec![state],
        }];
        if let Some(reason) = &overview.ended {
            children.push(caption(reason.clone()));
            children.push(action(
                "events-again",
                Icon::Refresh,
                self.tr("Reprendre", "Resume"),
                ButtonStyle::Secondary,
                false,
            ));
        }
        if overview.events.is_empty() {
            if overview.stream.is_some() {
                children.push(caption(self.tr("Rien pour l'instant.", "Nothing yet.")));
            }
            return View::Card { children };
        }
        let rows = overview
            .events
            .iter()
            .take(MAX_SHOWN)
            .map(|e| {
                let (what, bad) = self.sentence(e);
                (
                    e.seq.to_string(),
                    vec![
                        caption(
                            self.stacks
                                .clock
                                .as_ref()
                                .map_or_else(String::new, |c| c.moment(e.time, self.english)),
                        ),
                        lines(vec![
                            text(
                                match e.what {
                                    What::Pruned(_) => self.tr("Nettoyage", "Cleanup").into(),
                                    _ => e.name.clone(),
                                },
                                TextStyle::Strong,
                            ),
                            text(
                                what,
                                if bad {
                                    TextStyle::Error
                                } else {
                                    TextStyle::Muted
                                },
                            ),
                        ]),
                    ],
                )
            })
            .collect();
        let columns = [
            (self.tr("Heure", "Time"), 2),
            (self.tr("Événement", "Event"), 5),
        ];
        children.push(grid("activity", &columns, rows));
        children.push(caption(self.tr(
            "Heure du serveur. Docker ne garde que ses 256 derniers événements.",
            "Server time. Docker only keeps its last 256 events.",
        )));
        View::Card { children }
    }

    /// Phrase d'un événement, et s'il signale un problème.
    fn sentence(&self, entry: &Entry) -> (String, bool) {
        let fixed = |fr: &str, en: &str| (self.tr(fr, en).to_owned(), false);
        match (&entry.what, entry.kind) {
            (What::Created, Kind::Volume) => fixed("volume créé", "volume created"),
            (What::Created, Kind::Network) => fixed("réseau créé", "network created"),
            (What::Created, _) => fixed("conteneur créé", "container created"),
            (What::Started, _) => fixed("a démarré", "started"),
            (What::Stopped(0), _) => fixed("s'est arrêté", "stopped"),
            // 137 et 143 : arrêt demandé, le plus souvent.
            (What::Stopped(code), _) => (
                format!("{} (code {code})", self.tr("s'est arrêté", "stopped")),
                !matches!(code, 137 | 143),
            ),
            (What::OutOfMemory, _) => (
                self.tr("a dépassé sa mémoire", "ran out of memory").into(),
                true,
            ),
            (What::Paused, _) => fixed("mis en pause", "paused"),
            (What::Resumed, _) => fixed("a repris", "resumed"),
            (What::Removed, Kind::Image) => fixed("image supprimée", "image removed"),
            (What::Removed, Kind::Volume) => fixed("volume supprimé", "volume removed"),
            (What::Removed, Kind::Network) => fixed("réseau supprimé", "network removed"),
            (What::Removed, _) => fixed("conteneur supprimé", "container removed"),
            (What::Renamed(old), _) => (
                format!("{} {old}", self.tr("nouveau nom de", "new name of")),
                false,
            ),
            (What::Healthy, _) => fixed("est sain", "is healthy"),
            (What::Unhealthy, _) => (
                self.tr("est devenu défaillant", "became unhealthy").into(),
                true,
            ),
            (What::Downloaded, _) => fixed("image téléchargée", "image pulled"),
            (What::Loaded, _) => fixed("image chargée", "image loaded"),
            (What::Tagged, _) => fixed("étiquette ajoutée", "tag added"),
            (What::Untagged, _) => fixed("étiquette retirée", "tag removed"),
            (What::Pruned(bytes), kind) => {
                let of = match kind {
                    Kind::Container => self.tr("conteneurs", "containers"),
                    Kind::Image => "images",
                    Kind::Volume => "volumes",
                    Kind::Network => self.tr("réseaux", "networks"),
                    Kind::Builder => self.tr("cache de construction", "build cache"),
                };
                (
                    format!(
                        "{of}{} {} {}",
                        self.tr(" :", ":"),
                        size(*bytes),
                        self.tr("libérés", "freed")
                    ),
                    false,
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roselet_plugin_sdk::Plugin;
    use roselet_plugin_sdk::api::{Event, Permission, Response};

    use crate::containers::tests::{calls, click, page, reply};

    const INFO: &str =
        r#"{"NCPU":4,"MemTotal":8000000000,"SystemTime":"2026-12-26T14:40:00.5+01:00"}"#;

    /// Page ouverte sur la vue d'ensemble : un conteneur sain, un défaillant, un tué.
    fn home() -> (DockerPlugin, Response) {
        let mut plugin = DockerPlugin::default();
        plugin.handle(Event::Init {
            api: "0.5".into(),
            lang: "fr".into(),
            granted: vec![Permission::Docker],
            docker_hosts: vec![4],
        });
        let open = plugin.handle(Event::Open {
            section: "main".into(),
        });
        (plugin, open)
    }

    fn asked(response: &Response, what: &str) -> String {
        calls(response)
            .into_iter()
            .find(|(_, call)| call.contains(what))
            .unwrap_or_else(|| panic!("{what} : {:?}", response.requests))
            .0
    }

    fn list() -> String {
        json!([
            {"Id": "aaaaaaaaaaaa1111", "Names": ["/web"], "State": "running", "Status": "Up 2 hours (healthy)"},
            {"Id": "bbbbbbbbbbbb2222", "Names": ["/worker"], "State": "running",
             "Status": "Up 4 minutes (unhealthy)", "Labels": {"com.docker.compose.project": "taches"}},
            {"Id": "cccccccccccc3333", "Names": ["/backup"], "State": "exited", "Status": "Exited (137) 1 hour ago"}
        ])
        .to_string()
    }

    /// Flux d'activité demandé, avec son chemin.
    fn stream(response: &Response) -> (String, String) {
        response
            .requests
            .iter()
            .find_map(|r| match r {
                Request::DockerStream { id, path, post, .. } => {
                    assert!(!post);
                    Some((id.clone(), path.clone()))
                }
                _ => None,
            })
            .expect("flux")
    }

    fn event(kind: &str, action: &str, id: &str, about: Value) -> String {
        let line = json!({"Type": kind, "Action": action, "time": 1_798_292_000,
            "Actor": {"ID": id, "Attributes": about}});
        format!("{line}\n")
    }

    fn cancelled(response: &Response, id: &str) -> bool {
        response
            .requests
            .iter()
            .any(|r| matches!(r, Request::DockerCancel { id: found } if found == id))
    }

    #[test]
    fn the_home_page_points_at_the_unhealthy_container() {
        let (mut plugin, open) = home();
        let read = reply(&mut plugin, &asked(&open, "/containers/json"), 200, &list());
        let shown = page(&read);
        assert!(shown.contains("1 conteneur à regarder"), "{shown}");
        assert!(shown.contains("Défaillant") && shown.contains("depuis 4 min · stack taches"));
        assert!(shown.contains("2 / 3"));

        let opened = click(&mut plugin, "go:bbbbbbbbbbbb2222");
        assert_eq!(plugin.tab, Tab::Containers);
        assert!(
            stream(&opened)
                .1
                .starts_with("/containers/bbbbbbbbbbbb2222/logs")
        );
    }

    #[test]
    fn a_healthy_server_says_so() {
        let (mut plugin, open) = home();
        let list = r#"[{"Id":"aaaaaaaaaaaa1111","Names":["/web"],"State":"running","Status":"Up 2 hours"}]"#;
        let read = reply(&mut plugin, &asked(&open, "/containers/json"), 200, list);
        assert!(page(&read).contains("Tout va bien : 1 conteneur en marche."));
    }

    #[test]
    fn activity_is_followed_and_tells_a_memory_kill() {
        let (mut plugin, open) = home();
        reply(&mut plugin, &asked(&open, "/containers/json"), 200, &list());
        let (id, path) = stream(&reply(&mut plugin, &asked(&open, "/info"), 200, INFO));
        // 13:40:00 UTC, la veille.
        assert!(path.ends_with("&since=1798206000"), "{path}");
        assert!(path.contains("health_status") && !path.contains("exec"));

        let mut data = event(
            "container",
            "oom",
            "cccccccccccc3333",
            json!({"name": "backup"}),
        );
        data += &event(
            "container",
            "die",
            "cccccccccccc3333",
            json!({"name": "backup", "exitCode": "137"}),
        );
        data += &event(
            "container",
            "start",
            "x",
            json!({"name": "temporaire", LABEL: "v"}),
        );
        data += "pas du JSON\n";
        data += &event("image", "pull", "nginx:1.27", json!({"name": "nginx"}));
        let (first, rest) = data.split_at(70);
        assert!(
            plugin.events_data(&id, first) == Some((vec![], false)),
            "ligne coupée"
        );
        let told = plugin.handle(Event::DockerData {
            id: id.clone(),
            data: rest.into(),
        });
        asked(&told, "/containers/json");
        let shown = page(&told);
        assert!(shown.contains("a dépassé sa mémoire") && shown.contains("(code 137)"));
        assert!(shown.contains("nginx:1.27") && shown.contains("image téléchargée"));
        assert!(!shown.contains("temporaire"));
        assert!(shown.contains("2 conteneurs à regarder") && shown.contains("Mémoire dépassée"));

        let row = plugin.overview.events[1].seq.to_string();
        let opened = plugin.handle(Event::Ui(UiEvent::Row {
            id: "activity".into(),
            row,
        }));
        assert!(cancelled(&opened, &id), "plus suivie hors de la page");
        assert!(stream(&opened).1.contains("cccccccccccc3333"));
    }

    #[test]
    fn a_restarted_container_is_no_longer_out_of_memory() {
        let mut overview = Overview::default();
        let mut seq = 0;
        overview.feed(&event("container", "oom", "abc", json!({})), &mut seq);
        assert!(overview.out_of_memory("abc"));
        overview.feed(&event("container", "start", "abc", json!({})), &mut seq);
        assert!(!overview.out_of_memory("abc"));
    }

    #[test]
    fn a_lost_feed_waits_for_a_click() {
        let (mut plugin, open) = home();
        reply(&mut plugin, &asked(&open, "/containers/json"), 200, "[]");
        let (id, _) = stream(&reply(&mut plugin, &asked(&open, "/info"), 200, INFO));
        reply(&mut plugin, &asked(&open, "/system/df"), 500, "{}");
        let oom = event("container", "oom", "abc", json!({"name": "backup"}));
        plugin.events_data(&id, &oom).unwrap();
        let ended = plugin.handle(Event::DockerEnd {
            id,
            error: Some("connexion perdue".into()),
        });
        assert!(page(&ended).contains("connexion perdue"));
        let again = plugin.handle(Event::Timer { id: "live".into() });
        let paths: Vec<String> = calls(&again).into_iter().map(|c| c.1).collect();
        assert!(
            !paths
                .iter()
                .any(|p| p.contains("/info") || p.contains("/system/df")),
            "ni suivi ni calcul relancé : {paths:?}"
        );
        let clicked = click(&mut plugin, "events-again");
        let (id, _) = stream(&reply(&mut plugin, &asked(&clicked, "/info"), 200, INFO));
        assert!(plugin.overview.out_of_memory("abc"), "gardé en attendant");
        // Docker redonne le passé : il remplace l'ancien, sans doublon.
        plugin.events_data(&id, &oom).unwrap();
        plugin.events_data(&id, &oom).unwrap();
        assert_eq!(plugin.overview.events.len(), 2);
    }

    #[test]
    fn disk_use_is_read_in_both_forms() {
        let recent = json!({
            "ImageUsage": {"TotalSize": 100, "Reclaimable": 40},
            "VolumeUsage": {"TotalSize": 50, "Reclaimable": 5},
            "BuildCacheUsage": {"TotalSize": 7, "Reclaimable": 7}
        });
        assert_eq!((disk(&recent).total(), disk(&recent).free()), (157, 52));
        let old = json!({
            "LayersSize": 100,
            "Images": [{"Size": 80, "SharedSize": 30, "Containers": 0}, {"Size": 50, "SharedSize": 30, "Containers": 2}],
            "Containers": [{"SizeRw": 3, "State": "running"}, {"SizeRw": 4, "State": "exited"}, {"State": "exited"}],
            "Volumes": [{"UsageData": {"Size": 20, "RefCount": 0}}, {"UsageData": {"Size": -1, "RefCount": 0}}, {"UsageData": {"Size": 9, "RefCount": 1}}],
            "BuildCache": [{"Size": 6, "InUse": false, "Shared": false}, {"Size": 2, "InUse": true, "Shared": false}, {"Size": 99, "Shared": true}]
        });
        let old = disk(&old);
        assert_eq!(
            old.images,
            Use {
                total: 100,
                free: 50
            }
        );
        assert_eq!(old.containers, Use { total: 7, free: 4 });
        assert_eq!(
            old.volumes,
            Use {
                total: 29,
                free: 20
            }
        );
        assert_eq!(old.cache, Use { total: 8, free: 6 });
    }

    /// Répond à tout un tour de relevés sans mémoire ; `processes` : réponse aux `top`
    /// (`None` = refusés). Rend la page dessinée à la fin.
    fn measure(plugin: &mut DockerPlugin, round: &Response, processes: Option<&str>) -> Response {
        const NO_MEMORY: &str = r#"{"cpu_stats":{"cpu_usage":{"total_usage":5},"system_cpu_usage":9,"online_cpus":4},"memory_stats":{}}"#;
        let mut waiting = calls(round);
        let mut last = None;
        while let Some((id, call)) = waiting.pop() {
            let response = if call.contains("/stats") {
                reply(plugin, &id, 200, NO_MEMORY)
            } else if call.contains("/top") {
                let (code, body) = processes.map_or((500, "{}"), |body| (200, body));
                reply(plugin, &id, code, body)
            } else {
                continue;
            };
            waiting.extend(calls(&response));
            if response.view.is_some() {
                last = Some(response);
            }
        }
        last.expect("page")
    }

    #[test]
    fn memory_is_estimated_from_the_processes_when_the_kernel_does_not_count_it() {
        const TOP: &str =
            r#"{"Titles":["PID","RSS"],"Processes":[["10","1000000"],["11","24000"],["12","?"]]}"#;
        let (mut plugin, open) = home();
        reply(&mut plugin, &asked(&open, "/info"), 200, INFO);
        let round = reply(&mut plugin, &asked(&open, "/containers/json"), 200, &list());
        let shown = page(&measure(&mut plugin, &round, Some(TOP)));
        assert!(
            shown.contains("≈ ") && shown.contains("estimée, sur"),
            "{shown}"
        );
        assert!(shown.contains(r#""selected":"memory""#), "{shown}");
        assert!(shown.contains("cgroup_enable=memory"));
        assert!(!shown.contains("non mesurée"));
        let known = plugin
            .real_containers()
            .find_map(|c| plugin.list.sample(&c.id));
        assert_eq!(known.unwrap().memory, Some(1_024_000 * 1024));
        // Tour suivant : l'estimation reste, sans relancer `ps` à chaque fois.
        let timer = plugin.handle(Event::Timer { id: "live".into() });
        let round = reply(
            &mut plugin,
            &asked(&timer, "/containers/json"),
            200,
            &list(),
        );
        for (id, call) in calls(&round).into_iter().filter(|c| c.1.contains("/stats")) {
            let next = reply(&mut plugin, &id, 200, r#"{"memory_stats":{}}"#);
            assert!(calls(&next).iter().all(|c| !c.1.contains("/top")), "{call}");
        }
        let known = plugin
            .real_containers()
            .find_map(|c| plugin.list.sample(&c.id));
        assert!(known.unwrap().estimated);
    }

    #[test]
    fn a_server_that_does_not_count_memory_says_so() {
        let (mut plugin, open) = home();
        reply(&mut plugin, &asked(&open, "/info"), 200, INFO);
        let round = reply(&mut plugin, &asked(&open, "/containers/json"), 200, &list());
        let last = page(&measure(&mut plugin, &round, None));
        assert!(
            last.contains("non mesurée par ce serveur") && !last.contains("0 B"),
            "{last}"
        );
        assert!(last.contains(r#""selected":"cpu""#), "{last}");
        let chosen = plugin.handle(Event::Ui(UiEvent::Select {
            id: "top-by".into(),
            value: "memory".into(),
        }));
        assert!(page(&chosen).contains("cgroup_enable=memory"));
    }

    #[test]
    fn back_returns_to_the_page_it_came_from() {
        let (mut plugin, open) = home();
        reply(&mut plugin, &asked(&open, "/containers/json"), 200, &list());
        click(&mut plugin, "go:bbbbbbbbbbbb2222");
        assert_eq!(plugin.tab, Tab::Containers);
        click(&mut plugin, "close");
        assert_eq!(plugin.tab, Tab::Overview);

        // Depuis la liste : la liste.
        let tab = |plugin: &mut DockerPlugin, value: &str| {
            let (id, value) = ("tab".into(), value.into());
            plugin.handle(Event::Ui(UiEvent::Select { id, value }))
        };
        tab(&mut plugin, Tab::Containers.id());
        let (id, row) = ("group:taches".into(), "bbbbbbbbbbbb2222".into());
        plugin.handle(Event::Ui(UiEvent::Row { id, row }));
        assert!(plugin.detail.is_some());
        click(&mut plugin, "close");
        assert!(plugin.tab == Tab::Containers && plugin.detail.is_none());

        // Un conteneur supprimé entre-temps est sauté.
        plugin.open_container("aaaaaaaaaaaa1111".into());
        plugin.trail = vec![
            crate::nav::Page::List(Tab::Networks),
            crate::nav::Page::Container("disparu".into()),
        ];
        click(&mut plugin, "close");
        assert!(plugin.tab == Tab::Networks && plugin.trail.is_empty());
    }

    #[test]
    fn the_mouse_buttons_follow_the_same_path_both_ways() {
        use crate::nav::Page;
        use roselet_plugin_sdk::api::History;
        let (mut plugin, open) = home();
        reply(&mut plugin, &asked(&open, "/containers/json"), 200, &list());
        let go = |plugin: &mut DockerPlugin, back| {
            plugin.handle(Event::Navigate { back }).history.unwrap()
        };
        let is = |back, forward| History { back, forward };
        let card = Page::Container("bbbbbbbbbbbb2222".into());
        // Première page : le bouton est laissé à Roselet.
        assert_eq!(plugin.history(), is(false, false));
        let (id, value) = ("tab".into(), Tab::Containers.id().into());
        plugin.handle(Event::Ui(UiEvent::Select { id, value }));
        let (id, row) = ("group:taches".into(), "bbbbbbbbbbbb2222".into());
        plugin.handle(Event::Ui(UiEvent::Row { id, row }));
        assert_eq!(plugin.history(), is(true, false));

        assert_eq!(go(&mut plugin, true), is(true, true));
        assert_eq!(plugin.current_page(), Page::List(Tab::Containers));
        assert_eq!(go(&mut plugin, true), is(false, true));
        assert_eq!(plugin.current_page(), Page::List(Tab::Overview));
        assert_eq!(go(&mut plugin, true), is(false, true));
        assert_eq!(go(&mut plugin, false), is(true, true));
        assert_eq!(go(&mut plugin, false), is(true, false));
        assert_eq!(plugin.current_page(), card);

        // La flèche de la fiche compte aussi comme un retour ; aller ailleurs oublie la suite.
        click(&mut plugin, "close");
        assert_eq!(plugin.history(), is(true, true));
        let (id, value) = ("tab".into(), Tab::Networks.id().into());
        plugin.handle(Event::Ui(UiEvent::Select { id, value }));
        assert_eq!(plugin.history(), is(true, false));

        // Un formulaire ouvert retient les deux boutons, et garde la saisie.
        click(&mut plugin, "res-new");
        assert_eq!(go(&mut plugin, true), is(true, true));
        assert!(plugin.res.panel.is_some() && plugin.tab == Tab::Networks);
        click(&mut plugin, "res-panel-close");
        go(&mut plugin, true);
        assert_eq!(plugin.tab, Tab::Containers);
    }

    #[test]
    fn cleaning_starts_in_the_right_tab() {
        let (mut plugin, open) = home();
        reply(&mut plugin, &asked(&open, "/containers/json"), 200, &list());
        let usage = r#"{"VolumeUsage":{"TotalSize":3000000,"Reclaimable":2000000}}"#;
        let shown = page(&reply(&mut plugin, &asked(&open, "/system/df"), 200, usage));
        assert!(shown.contains("2.0 MB récupérables"), "{shown}");
        let clicked = click(&mut plugin, "go-volumes");
        assert!(plugin.tab == Tab::Volumes && page(&clicked).contains("Volumes sans nom"));
        assert!(
            clicked
                .requests
                .iter()
                .all(|r| !matches!(r, Request::Docker { method, .. } if method != "GET"))
        );
    }

    #[test]
    fn the_load_of_every_container_is_added_up() {
        let (mut plugin, open) = home();
        reply(&mut plugin, &asked(&open, "/info"), 200, INFO);
        let mut round = reply(&mut plugin, &asked(&open, "/containers/json"), 200, &list());
        let mut last = String::new();
        for turn in 1..=2u64 {
            for (id, _) in calls(&round).into_iter().filter(|c| c.1.contains("/stats")) {
                let body = json!({
                    "cpu_stats": {"cpu_usage": {"total_usage": turn * 100}, "system_cpu_usage": turn * 1000, "online_cpus": 4},
                    "memory_stats": {"usage": 1_000_000_000u64, "limit": 8_000_000_000u64}
                });
                let response = reply(&mut plugin, &id, 200, &body.to_string());
                if response.view.is_some() {
                    last = page(&response);
                }
            }
            let timer = plugin.handle(Event::Timer { id: "live".into() });
            round = reply(
                &mut plugin,
                &asked(&timer, "/containers/json"),
                200,
                &list(),
            );
        }
        // Deux conteneurs à 40 % d'un cœur, sur quatre cœurs ; 1 Go chacun sur 8.
        assert_eq!(plugin.overview.cpu, [200]);
        assert_eq!(plugin.overview.memory, [250, 250]);
        assert!(last.contains("20,0 %") && last.contains("2.0 GB"), "{last}");
    }
}
