//! Liste des conteneurs : groupes par projet compose, recherche, filtres, processeur et
//! mémoire en direct, actions par ligne ou sur plusieurs conteneurs.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde_json::Value;
use sshrust_plugin_sdk::api::{
    ButtonStyle, GridColumn, GridRow, Icon, Request, TabItem, TextStyle, Tone, UiEvent, View,
};
use sshrust_plugin_sdk::view::{card, muted, row, text};

use crate::{
    Container, DockerPlugin, Tab, action, caption, daemon_message, is_container_ref, size, status,
};

/// Conteneurs dessinés au plus : une page est limitée à 5 000 éléments.
const MAX_ROWS: usize = 150;
/// Demandes de statistiques ou d'actions en même temps (SSHRUST en permet 16 en tout).
const PARALLEL: usize = 4;
/// Valeurs gardées pour chaque courbe.
const HISTORY: usize = 60;
/// Secondes entre deux relevés ; le premier processeur demande deux relevés rapprochés.
const PERIOD: u32 = 5;
const FIRST_PERIOD: u32 = 2;
const TIMER: &str = "live";
/// Tours entre deux lectures des processus : chacune lance un `ps` sur le serveur.
const PROCESS_ROUNDS: u8 = 4;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Health {
    #[default]
    None,
    Starting,
    Healthy,
    Unhealthy,
}

impl Container {
    /// État de santé, écrit par Docker à la fin de `Status`.
    pub fn health(&self) -> Health {
        if self.state != "running" {
            Health::None
        } else if self.status.ends_with("(healthy)") {
            Health::Healthy
        } else if self.status.ends_with("(unhealthy)") {
            Health::Unhealthy
        } else if self.status.ends_with("(health: starting)") {
            Health::Starting
        } else {
            Health::None
        }
    }

    pub fn exit_code(&self) -> Option<i64> {
        let code = self.status.strip_prefix("Exited (")?;
        code.split_once(')')?.0.parse().ok()
    }

    /// Demande l'attention : défaillant, redémarre en boucle, mort, ou terminé en erreur.
    /// 137 et 143 = arrêt demandé (`docker stop`), pas une erreur ; un arrêt par manque de
    /// mémoire donne aussi 137, la liste de Docker ne permet pas de les distinguer.
    pub fn has_problem(&self) -> bool {
        self.health() == Health::Unhealthy
            || matches!(self.state.as_str(), "restarting" | "dead")
            || (self.state == "exited" && !matches!(self.exit_code(), None | Some(0 | 137 | 143)))
    }

    /// En marche, en pause ou en redémarrage : `stop` a un sens, `start` non.
    pub(crate) fn is_up(&self) -> bool {
        matches!(self.state.as_str(), "running" | "paused" | "restarting")
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Filter {
    #[default]
    All,
    Running,
    Stopped,
    Problems,
}

impl Filter {
    const ALL: [Filter; 4] = [Self::All, Self::Running, Self::Stopped, Self::Problems];

    fn id(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Problems => "problems",
        }
    }

    fn keeps(self, c: &Container) -> bool {
        match self {
            Self::All => true,
            Self::Running => c.is_up(),
            Self::Stopped => !c.is_up(),
            Self::Problems => c.has_problem(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verb {
    Start,
    Stop,
    Restart,
    Remove,
}

impl Verb {
    fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "start" => Self::Start,
            "stop" => Self::Stop,
            "restart" => Self::Restart,
            "remove" => Self::Remove,
            _ => return None,
        })
    }

    /// L'action a un sens pour ce conteneur (Docker refuse de supprimer un conteneur en marche).
    fn applies(self, c: &Container) -> bool {
        match self {
            Self::Start | Self::Remove => !c.is_up(),
            Self::Stop | Self::Restart => c.is_up(),
        }
    }

    fn call(self, id: &str) -> (&'static str, String) {
        match self {
            Self::Start => ("POST", format!("/containers/{id}/start")),
            Self::Stop => ("POST", format!("/containers/{id}/stop")),
            Self::Restart => ("POST", format!("/containers/{id}/restart")),
            Self::Remove => ("DELETE", format!("/containers/{id}")),
        }
    }
}

/// Derniers relevés d'un conteneur.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    /// Compteurs du relevé précédent : temps du conteneur, temps de la machine.
    last: Option<(u64, u64)>,
    /// Dixièmes de pour cent, comme `docker stats` (100 % = un cœur).
    pub cpu: Vec<u32>,
    /// Absente si le noyau du serveur ne la compte pas (Raspberry Pi OS par défaut) et que
    /// ses processus n'ont pas encore été lus.
    pub memory: Option<u64>,
    /// `memory` vient de la liste des processus : un ordre de grandeur, car la mémoire
    /// partagée entre eux est comptée plusieurs fois.
    pub estimated: bool,
    /// Tours à passer avant de relire les processus ; `None` = le serveur a refusé.
    rest: Option<u8>,
    pub limit: u64,
    /// Mémoire en pour cent de la limite, comme `cpu` au fil des relevés.
    pub memory_curve: Vec<u32>,
    /// Octets reçus et envoyés, puis lus et écrits, depuis le démarrage du conteneur.
    pub network: (u64, u64),
    pub disk: (u64, u64),
}

impl Default for Sample {
    fn default() -> Self {
        Self {
            last: None,
            cpu: Vec::new(),
            memory: None,
            estimated: false,
            rest: Some(0),
            limit: 0,
            memory_curve: Vec::new(),
            network: (0, 0),
            disk: (0, 0),
        }
    }
}

impl Sample {
    /// Le noyau ne donne pas la mémoire : il faut lire les processus à ce tour.
    fn wants_processes(&mut self) -> bool {
        if self.memory.is_some() && !self.estimated {
            return false;
        }
        match &mut self.rest {
            Some(0) => true,
            Some(rest) => {
                *rest -= 1;
                false
            }
            None => false,
        }
    }

    /// Réponse de `GET /containers/{id}/top` : somme de la mémoire des processus, en Kio.
    fn estimate(&mut self, json: Option<&Value>) {
        let kib = json.and_then(|json| {
            let titles = json["Titles"].as_array()?;
            let column = titles.iter().position(|t| t == "RSS")?;
            let rows = json["Processes"].as_array()?;
            let used = rows
                .iter()
                .filter_map(|row| row[column].as_str()?.parse::<u64>().ok());
            Some(used.fold(0, u64::saturating_add))
        });
        let Some(kib) = kib.filter(|kib| *kib > 0) else {
            self.rest = None;
            self.memory = None;
            self.estimated = false;
            return;
        };
        self.rest = Some(PROCESS_ROUNDS);
        self.memory = Some(kib.saturating_mul(1024));
        self.estimated = true;
    }

    /// Ajoute une réponse de `GET /containers/{id}/stats?stream=false&one-shot=true`. Le
    /// processeur se calcule entre deux réponses : la première ne donne que la mémoire.
    pub fn add(&mut self, json: &Value) {
        let cpu = &json["cpu_stats"];
        let total = cpu["cpu_usage"]["total_usage"].as_u64().unwrap_or(0);
        let system = cpu["system_cpu_usage"].as_u64().unwrap_or(0);
        let cpus = cpu["online_cpus"].as_u64().unwrap_or(1).max(1);
        if let Some((old_total, old_system)) = self.last.replace((total, system))
            && system > old_system
        {
            // Compteur reparti de zéro (conteneur relancé) : 0, pas une valeur négative.
            let used = total.saturating_sub(old_total) as f64;
            let share = used / (system - old_system) as f64 * cpus as f64;
            self.cpu.push((share * 1000.0).round() as u32);
            let extra = self.cpu.len().saturating_sub(HISTORY);
            self.cpu.drain(..extra);
        }
        let memory = &json["memory_stats"];
        // Comme `docker stats` : le cache de fichiers inactif n'est pas compté
        // (cgroup v2, puis v1).
        let cache = memory["stats"]["inactive_file"]
            .as_u64()
            .or(memory["stats"]["total_inactive_file"].as_u64())
            .unwrap_or(0);
        // Un conteneur en marche n'occupe jamais zéro octet.
        let measured = memory["usage"]
            .as_u64()
            .filter(|used| *used > 0)
            .map(|used| used.saturating_sub(cache));
        // Une estimation reste affichée jusqu'à la suivante.
        if measured.is_some() || !self.estimated {
            self.memory = measured;
            self.estimated = false;
        }
        self.limit = memory["limit"].as_u64().unwrap_or(0);
        if measured.is_some() {
            self.memory_curve.push(u32::from(self.memory_percent()));
        }
        let extra = self.memory_curve.len().saturating_sub(HISTORY);
        self.memory_curve.drain(..extra);
        let bytes = |v: &Value| v.as_u64().unwrap_or(0);
        self.network = (0, 0);
        for network in json["networks"].as_object().into_iter().flatten() {
            self.network.0 += bytes(&network.1["rx_bytes"]);
            self.network.1 += bytes(&network.1["tx_bytes"]);
        }
        self.disk = (0, 0);
        let disks = &json["blkio_stats"]["io_service_bytes_recursive"];
        for entry in disks.as_array().into_iter().flatten() {
            // « Read » avec cgroup v1, « read » avec v2.
            match entry["op"].as_str() {
                Some("Read" | "read") => self.disk.0 += bytes(&entry["value"]),
                Some("Write" | "write") => self.disk.1 += bytes(&entry["value"]),
                _ => {}
            }
        }
    }

    pub(crate) fn memory_percent(&self) -> u8 {
        self.memory
            .unwrap_or(0)
            .saturating_mul(100)
            .checked_div(self.limit)
            .unwrap_or(0)
            .min(100) as u8
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    Stats,
    /// Mémoire des processus, quand les statistiques ne l'ont pas.
    Processes,
}

#[derive(Debug)]
struct Live {
    on: bool,
    /// Conteneurs qui restent à lire dans ce tour.
    queue: VecDeque<(String, Reading)>,
    /// Lectures en cours : demande → conteneur.
    pending: BTreeMap<String, (String, Reading)>,
    samples: BTreeMap<String, Sample>,
}

impl Default for Live {
    fn default() -> Self {
        Self {
            on: true,
            queue: VecDeque::new(),
            pending: BTreeMap::new(),
            samples: BTreeMap::new(),
        }
    }
}

/// Actions demandées, quelques-unes à la fois.
#[derive(Debug, Default)]
struct Jobs {
    queue: VecDeque<(Verb, String)>,
    pending: BTreeMap<String, (Verb, String)>,
    done: usize,
    errors: Vec<String>,
}

#[derive(Debug, Default)]
pub(crate) struct List {
    filter: Filter,
    search: String,
    /// Valeur donnée au champ de recherche. Elle ne suit PAS la frappe : SSHRUST garde le
    /// texte tapé tant qu'elle ne change pas (sinon une frappe rapide perdrait des lettres).
    search_shown: String,
    /// Groupes repliés.
    closed: BTreeSet<String>,
    checked: BTreeSet<String>,
    /// Action qui attend une confirmation.
    ask: Option<(Verb, Vec<String>)>,
    live: Live,
    jobs: Jobs,
}

impl List {
    /// Autre hôte : tout est oublié, sauf le choix « Direct ».
    pub(crate) fn reset(&mut self) {
        let on = self.live.on;
        *self = Self::default();
        self.live.on = on;
    }

    /// La liste quitte l'écran : le champ de recherche reviendra avec son texte.
    pub(crate) fn hide(&mut self) {
        self.search_shown = self.search.clone();
        self.ask = None;
        self.stop_round();
    }

    /// Abandonne le relevé en cours (ses réponses seront ignorées).
    pub(crate) fn stop_round(&mut self) {
        self.live.queue.clear();
        self.live.pending.clear();
    }

    /// La liste s'ouvrira sur ces conteneurs, sans la recherche précédente.
    pub(crate) fn show_problems(&mut self) {
        self.search.clear();
        self.filter = Filter::Problems;
    }

    pub(crate) fn show_stopped(&mut self) {
        self.search.clear();
        self.filter = Filter::Stopped;
    }

    pub(crate) fn is_live(&self) -> bool {
        self.live.on
    }

    pub(crate) fn sample(&self, id: &str) -> Option<&Sample> {
        self.live.samples.get(id)
    }

    pub(crate) fn is_busy(&self, id: &str) -> bool {
        self.jobs.queue.iter().any(|(_, c)| c == id)
            || self.jobs.pending.values().any(|(_, c)| c == id)
    }
}

/// Mémoire d'un relevé : « ≈ » devant une estimation, un tiret si elle est inconnue.
pub(crate) fn memory_text(sample: &Sample) -> String {
    match sample.memory {
        Some(used) if sample.estimated => format!("≈ {}", size(used)),
        Some(used) => size(used),
        None => "—".into(),
    }
}

/// Durée écrite par Docker (« 2 hours », « About a minute ») en français court.
fn french_duration(text: &str) -> String {
    let mut words = text.split_whitespace();
    let (Some(count), Some(unit)) = (words.next(), words.next()) else {
        return text.to_owned();
    };
    let (count, unit) = match (count, unit, words.next()) {
        ("About", _, Some(unit)) => (1, unit),
        ("Less", ..) => return "moins d’une seconde".into(),
        _ => match count.parse::<u32>() {
            Ok(count) => (count, unit),
            Err(_) => return text.to_owned(),
        },
    };
    let unit = match unit.trim_end_matches('s') {
        "second" => "s",
        "minute" => "min",
        "hour" => "h",
        "day" => "j",
        "week" => "sem.",
        "month" => "mois",
        "year" if count > 1 => "ans",
        "year" => "an",
        _ => return text.to_owned(),
    };
    format!("{count} {unit}")
}

impl DockerPlugin {
    pub(crate) fn container(&self, id: &str) -> Option<&Container> {
        self.containers.iter().find(|c| c.id == id)
    }

    pub(crate) fn next_id(&mut self, prefix: &str) -> String {
        self.seq += 1;
        format!("{prefix}-{}", self.seq)
    }

    /// Conteneurs qui passent la recherche (nom, image, ports, projet) et le filtre.
    fn matching(&self, filter: Filter) -> Vec<&Container> {
        let wanted = self.list.search.trim().to_lowercase();
        self.containers
            .iter()
            .filter(|c| filter.keeps(c))
            .filter(|c| {
                [&c.name, &c.image, &c.ports, &c.project]
                    .iter()
                    .any(|field| field.to_lowercase().contains(&wanted))
            })
            .collect()
    }

    /// Conteneurs affichés, dans l'ordre : projets par nom, puis ceux sans projet.
    fn shown(&self) -> Vec<&Container> {
        let mut found = self.matching(self.list.filter);
        found.sort_by_key(|c| (c.project.is_empty(), &c.project, &c.name));
        found.truncate(MAX_ROWS);
        found
    }

    /// Événements de la liste ; `None` = pas pour elle.
    pub(crate) fn list_ui(&mut self, event: &UiEvent) -> Option<Vec<Request>> {
        match event {
            UiEvent::Input { id, value } if id == "search" => {
                self.list.search = value.clone();
                Some(Vec::new())
            }
            // Entrée fait réafficher la valeur du plugin : elle doit être à jour.
            UiEvent::Submit { id } if id == "search" => {
                self.list.search_shown = self.list.search.clone();
                Some(Vec::new())
            }
            UiEvent::Select { id, value } if id == "filter" => {
                self.list.filter = Filter::ALL
                    .into_iter()
                    .find(|f| f.id() == value)
                    .unwrap_or_default();
                Some(Vec::new())
            }
            UiEvent::Toggle { id, value } if id == "live" => {
                self.list.live.on = *value;
                self.list.stop_round();
                Some(if *value { self.refresh() } else { Vec::new() })
            }
            UiEvent::Check { id, row, value } => {
                let group = id.strip_prefix("group:")?;
                let ids: Vec<String> = self
                    .shown()
                    .into_iter()
                    .filter(|c| c.project == group && (row.is_empty() || c.id == *row))
                    .map(|c| c.id.clone())
                    .collect();
                for id in ids {
                    if *value {
                        self.list.checked.insert(id);
                    } else {
                        self.list.checked.remove(&id);
                    }
                }
                self.list.ask = None;
                Some(Vec::new())
            }
            UiEvent::Click { id } => self.list_click(id),
            _ => None,
        }
    }

    fn list_click(&mut self, id: &str) -> Option<Vec<Request>> {
        if let Some(group) = id.strip_prefix("group-toggle:") {
            if !self.list.closed.remove(group) {
                self.list.closed.insert(group.to_owned());
            }
            return Some(Vec::new());
        }
        if let Some(target) = id.strip_prefix("do:") {
            let (word, container) = target.split_once(':')?;
            // Seulement un conteneur de la liste : son identifiant a été vérifié.
            let found = self.container(container)?.clone();
            return Some(match (word, Verb::parse(word)) {
                ("logs", _) => self.open_container(found.id),
                ("shell", _) => self.shell(&found),
                (_, Some(Verb::Remove)) => {
                    self.list.ask = Some((Verb::Remove, vec![found.id]));
                    Vec::new()
                }
                (_, Some(verb)) => self.run(verb, vec![found.id]),
                _ => Vec::new(),
            });
        }
        if let Some(word) = id.strip_prefix("bulk-") {
            if word == "clear" {
                self.list.checked.clear();
                self.list.ask = None;
                return Some(Vec::new());
            }
            let verb = Verb::parse(word)?;
            let ids = self.checked_for(verb);
            return Some(match verb {
                _ if ids.is_empty() => Vec::new(),
                Verb::Start => self.run(verb, ids),
                _ => {
                    self.list.ask = Some((verb, ids));
                    Vec::new()
                }
            });
        }
        match id {
            "ask-ok" => {
                let (verb, ids) = self.list.ask.take()?;
                Some(self.run(verb, ids))
            }
            "ask-cancel" => {
                self.list.ask = None;
                Some(Vec::new())
            }
            _ => None,
        }
    }

    /// Conteneurs cochés auxquels l'action s'applique.
    fn checked_for(&self, verb: Verb) -> Vec<String> {
        self.containers
            .iter()
            .filter(|c| self.list.checked.contains(&c.id) && verb.applies(c))
            .map(|c| c.id.clone())
            .collect()
    }

    /// SSHRUST demande confirmation puis ouvre un onglet terminal ; rien ne revient ici. Le
    /// nom (« web ») plutôt que l'id de 64 caractères : c'est lui que l'utilisateur reconnaît.
    pub(crate) fn shell(&self, container: &Container) -> Vec<Request> {
        let name = if is_container_ref(&container.name) {
            &container.name
        } else {
            &container.id
        };
        self.host
            .map(|host| Request::DockerShell {
                host,
                container: name.clone(),
            })
            .into_iter()
            .collect()
    }

    fn run(&mut self, verb: Verb, ids: Vec<String>) -> Vec<Request> {
        for id in ids {
            if !self.is_busy(&id) {
                self.list.checked.remove(&id);
                self.list.jobs.queue.push_back((verb, id));
            }
        }
        self.next_jobs()
    }

    fn next_jobs(&mut self) -> Vec<Request> {
        let Some(host) = self.host else {
            return Vec::new();
        };
        let mut requests = Vec::new();
        while self.list.jobs.pending.len() < PARALLEL {
            let Some((verb, container)) = self.list.jobs.queue.pop_front() else {
                break;
            };
            let id = self.next_id("job");
            let (method, path) = verb.call(&container);
            self.list.jobs.pending.insert(id.clone(), (verb, container));
            requests.push(Request::Docker {
                id,
                host,
                method: method.into(),
                path,
                body: None,
            });
        }
        requests
    }

    /// Fin d'une action ; après la dernière, le résultat est affiché et la liste relue.
    fn job_done(&mut self, container: &str, failure: Option<String>) -> Vec<Request> {
        match failure {
            None => self.list.jobs.done += 1,
            Some(reason) => {
                let name = self
                    .container(container)
                    .map_or(container, |c| c.name.as_str());
                let line = format!("{name} : {reason}");
                self.list.jobs.errors.push(line);
            }
        }
        let mut requests = self.next_jobs();
        if self.list.jobs.pending.is_empty() {
            let jobs = std::mem::take(&mut self.list.jobs);
            self.error = (!jobs.errors.is_empty()).then(|| jobs.errors.join("\n"));
            self.notice = match jobs.done {
                0 => None,
                1 => Some(self.tr("Fait.", "Done.").into()),
                n => Some(format!(
                    "{} {n} {}",
                    self.tr("Fait :", "Done:"),
                    self.tr("conteneurs.", "containers.")
                )),
            };
            if self.tab == Tab::Containers {
                // L'erreur d'une action reste affichée pendant que la liste est relue.
                self.keep_error = self.error.is_some();
                requests.extend(self.refresh());
            }
        }
        requests
    }

    /// Réponse à une action ou à un relevé ; `None` = pas pour la liste. Le booléen dit si la
    /// page a changé (un relevé n'est dessiné qu'à la fin du tour).
    pub(crate) fn list_reply(
        &mut self,
        id: &str,
        reply: Result<(u16, &str), &str>,
    ) -> Option<(Vec<Request>, bool)> {
        if let Some((_, container)) = self.list.jobs.pending.remove(id) {
            let failure = match reply {
                Ok((200..=299 | 304, _)) => None,
                Ok((code, body)) => Some(format!("HTTP {code} : {}", daemon_message(body))),
                Err(error) => Some(error.to_owned()),
            };
            return Some((self.job_done(&container, failure), true));
        }
        let (container, reading) = self.list.live.pending.remove(id)?;
        let json = match reply {
            Ok((200, body)) => Some(serde_json::from_str(body).unwrap_or(Value::Null)),
            _ => None,
        };
        let live = &mut self.list.live;
        match (reading, json) {
            (Reading::Stats, Some(json)) => {
                let sample = live.samples.entry(container.clone()).or_default();
                sample.add(&json);
                if sample.wants_processes() {
                    live.queue.push_front((container, Reading::Processes));
                }
            }
            (Reading::Stats, None) => {
                live.samples.remove(&container);
            }
            (Reading::Processes, json) => {
                if let Some(sample) = live.samples.get_mut(&container) {
                    sample.estimate(json.as_ref());
                }
            }
        }
        Some(self.next_samples())
    }

    fn next_samples(&mut self) -> (Vec<Request>, bool) {
        let Some(host) = self.host else {
            return (Vec::new(), false);
        };
        let mut requests = Vec::new();
        while self.list.live.pending.len() < PARALLEL {
            let Some((container, reading)) = self.list.live.queue.pop_front() else {
                break;
            };
            let id = self.next_id("live");
            let path = match reading {
                Reading::Stats => {
                    format!("/containers/{container}/stats?stream=false&one-shot=true")
                }
                Reading::Processes => {
                    format!("/containers/{container}/top?ps_args=-eo%20pid,rss")
                }
            };
            self.list
                .live
                .pending
                .insert(id.clone(), (container, reading));
            requests.push(Request::Docker {
                id,
                host,
                method: "GET".into(),
                path,
                body: None,
            });
        }
        let finished = self.list.live.pending.is_empty();
        if finished {
            if self.tab == Tab::Overview {
                self.overview_round();
            }
            requests.push(self.next_round());
        }
        (requests, finished)
    }

    fn next_round(&self) -> Request {
        let waiting = self.list.live.samples.values().any(|s| s.cpu.is_empty());
        Request::Timer {
            id: TIMER.into(),
            seconds: if waiting { FIRST_PERIOD } else { PERIOD },
        }
    }

    /// La liste vient d'être lue : cases et relevés des conteneurs disparus oubliés, puis
    /// relevé des conteneurs affichés.
    pub(crate) fn list_read(&mut self) -> Vec<Request> {
        let running: BTreeSet<&String> = self
            .containers
            .iter()
            .filter(|c| c.state == "running")
            .map(|c| &c.id)
            .collect();
        self.list.live.samples.retain(|id, _| running.contains(id));
        let known: BTreeSet<&String> = self.containers.iter().map(|c| &c.id).collect();
        self.list.checked.retain(|id| known.contains(id));
        if !self.list.live.on {
            return Vec::new();
        }
        if !self.list.live.pending.is_empty() {
            return Vec::new();
        }
        self.start_round()
    }

    /// Relevé de ce qui est affiché : la liste, ou le seul conteneur de la fiche.
    pub(crate) fn start_round(&mut self) -> Vec<Request> {
        if !self.list.live.on {
            return Vec::new();
        }
        let ids: Vec<String> = if self.tab == Tab::Overview {
            self.real_containers()
                .filter(|c| c.state == "running")
                .take(MAX_ROWS)
                .map(|c| c.id.clone())
                .collect()
        } else if self.form.is_some() {
            Vec::new()
        } else if let Some(detail) = &self.detail {
            self.container(&detail.id)
                .filter(|c| c.state == "running")
                .map(|c| c.id.clone())
                .into_iter()
                .collect()
        } else {
            self.shown()
                .into_iter()
                .filter(|c| c.state == "running" && !self.list.closed.contains(&c.project))
                .map(|c| c.id.clone())
                .collect()
        };
        self.list.live.queue = ids.into_iter().map(|id| (id, Reading::Stats)).collect();
        self.next_samples().0
    }

    /// Fin de la minuterie : la liste est relue, puis les statistiques.
    pub(crate) fn on_timer(&mut self, id: &str) -> Vec<Request> {
        let live = matches!(self.tab, Tab::Overview | Tab::Containers) && self.list.live.on;
        if id != TIMER || !live {
            return Vec::new();
        }
        if self.waiting.contains_key("list") || !self.list.live.pending.is_empty() {
            // Serveur lent : pas de demandes qui s'empilent.
            return vec![self.next_round()];
        }
        // Les erreurs déjà lues (action refusée) restent affichées.
        self.keep_error = self.error.is_some();
        self.refresh()
    }

    pub(crate) fn state_of(&self, c: &Container) -> (String, Tone) {
        let (label, tone) = match (c.state.as_str(), c.health()) {
            (_, Health::Healthy) => (self.tr("Sain", "Healthy"), Tone::Success),
            (_, Health::Unhealthy) => (self.tr("Défaillant", "Unhealthy"), Tone::Error),
            (_, Health::Starting) => (self.tr("Démarrage", "Starting"), Tone::Info),
            ("running", _) => (self.tr("En marche", "Running"), Tone::Success),
            ("paused", _) => (self.tr("En pause", "Paused"), Tone::Warning),
            ("restarting", _) => (self.tr("Redémarre", "Restarting"), Tone::Warning),
            ("created", _) => (self.tr("Créé", "Created"), Tone::Neutral),
            ("dead", _) => (self.tr("Mort", "Dead"), Tone::Error),
            ("exited", _) if c.has_problem() => (self.tr("Erreur", "Failed"), Tone::Error),
            ("exited", _) => (self.tr("Arrêté", "Stopped"), Tone::Neutral),
            (other, _) => (other, Tone::Neutral),
        };
        (label.to_owned(), tone)
    }

    /// « depuis 2 h », « code 1 · il y a 3 j ».
    pub(crate) fn since(&self, c: &Container) -> String {
        if let Some(rest) = c.status.strip_prefix("Up ") {
            let time = rest.split(" (").next().unwrap_or(rest);
            return if self.english {
                format!("for {time}")
            } else {
                format!("depuis {}", french_duration(time))
            };
        }
        let Some(code) = c.exit_code() else {
            return c.status.clone();
        };
        let when = c.status.split_once(") ").map_or("", |(_, when)| when);
        if self.english {
            return format!("code {code} · {when}");
        }
        let time = when.strip_suffix(" ago").unwrap_or(when);
        format!("code {code} · il y a {}", french_duration(time))
    }

    pub(crate) fn percent(&self, tenths: u32) -> String {
        let text = format!("{}.{} %", tenths / 10, tenths % 10);
        if self.english {
            text
        } else {
            text.replace('.', ",")
        }
    }

    pub(crate) fn list_view(&self) -> Vec<View> {
        if let Some((verb, ids)) = &self.list.ask {
            // Seule à l'écran : au-dessus d'une longue liste déjà défilée, elle ne se verrait pas.
            return vec![self.ask_view(*verb, ids)];
        }
        let mut out = vec![self.toolbar()];
        if !self.list.checked.is_empty() {
            out.push(self.bulk_view());
        }
        if self.containers.is_empty() {
            out.push(muted(if self.waiting.contains_key("list") {
                self.tr("Chargement…", "Loading…")
            } else {
                self.tr("Aucun conteneur.", "No container.")
            }));
            return out;
        }
        let total = self.matching(self.list.filter).len();
        let shown = self.shown();
        if shown.is_empty() {
            out.push(muted(
                self.tr("Aucun conteneur ne correspond.", "No matching container."),
            ));
        }
        for group in shown.chunk_by(|a, b| a.project == b.project) {
            out.push(self.group_view(group));
        }
        if total > MAX_ROWS {
            out.push(muted(if self.english {
                format!("{MAX_ROWS} of {total} containers shown: use the search.")
            } else {
                format!("{MAX_ROWS} conteneurs affichés sur {total} : utilisez la recherche.")
            }));
        }
        out
    }

    fn toolbar(&self) -> View {
        let items = Filter::ALL
            .into_iter()
            .map(|filter| TabItem {
                id: filter.id().into(),
                label: match filter {
                    Filter::All => self.tr("Tous", "All"),
                    Filter::Running => self.tr("En marche", "Running"),
                    Filter::Stopped => self.tr("Arrêtés", "Stopped"),
                    Filter::Problems => self.tr("Problèmes", "Problems"),
                }
                .into(),
                icon: None,
                count: Some(self.matching(filter).len() as u32),
            })
            .collect();
        View::Bar {
            start: vec![
                View::Search {
                    id: "search".into(),
                    value: self.list.search_shown.clone(),
                    placeholder: self
                        .tr("Nom, image, port, projet…", "Name, image, port, project…")
                        .into(),
                },
                View::Tabs {
                    id: "filter".into(),
                    items,
                    selected: self.list.filter.id().into(),
                },
            ],
            end: vec![
                View::Toggle {
                    id: "live".into(),
                    label: self.tr("Direct", "Live").into(),
                    value: self.list.live.on,
                },
                View::Action {
                    id: "new".into(),
                    icon: Icon::Plus,
                    label: self.tr("Nouveau", "New").into(),
                    style: ButtonStyle::Primary,
                    compact: false,
                    enabled: self.deploy.as_ref().is_none_or(|d| !d.is_running()),
                },
            ],
        }
    }

    fn bulk_view(&self) -> View {
        let count = self.list.checked.len();
        let mut end = Vec::new();
        for (verb, icon, id, label) in [
            (
                Verb::Start,
                Icon::Play,
                "bulk-start",
                self.tr("Démarrer", "Start"),
            ),
            (
                Verb::Restart,
                Icon::Restart,
                "bulk-restart",
                self.tr("Redémarrer", "Restart"),
            ),
            (
                Verb::Stop,
                Icon::Stop,
                "bulk-stop",
                self.tr("Arrêter", "Stop"),
            ),
            (
                Verb::Remove,
                Icon::Trash,
                "bulk-remove",
                self.tr("Supprimer", "Remove"),
            ),
        ] {
            // Le nombre dit à combien l'action s'applique (un conteneur arrêté ne s'arrête pas).
            let targets = self.checked_for(verb).len();
            end.push(View::Action {
                id: id.into(),
                icon,
                label: format!("{label} ({targets})"),
                style: match verb {
                    Verb::Remove => ButtonStyle::Danger,
                    _ => ButtonStyle::Secondary,
                },
                compact: false,
                enabled: targets > 0,
            });
        }
        end.push(action(
            "bulk-clear",
            Icon::Close,
            self.tr("Tout décocher", "Clear selection"),
            ButtonStyle::Ghost,
            true,
        ));
        let label = if self.english {
            format!("{count} selected")
        } else {
            format!("{count} sélectionné{}", if count > 1 { "s" } else { "" })
        };
        View::Notice {
            tone: Tone::Info,
            children: vec![View::Wrap {
                children: std::iter::once(text(label, TextStyle::Strong))
                    .chain(end)
                    .collect(),
            }],
        }
    }

    fn ask_view(&self, verb: Verb, ids: &[String]) -> View {
        let names: Vec<&str> = ids
            .iter()
            .filter_map(|id| self.container(id))
            .map(|c| c.name.as_str())
            .collect();
        let count = names.len();
        let mut list = names[..count.min(8)].join(", ");
        if count > 8 {
            list.push_str(&format!("… (+{})", count - 8));
        }
        let (question, tone, style, icon) = match verb {
            Verb::Remove => (
                self.tr("Supprimer ?", "Remove?"),
                Tone::Error,
                ButtonStyle::Danger,
                Icon::Trash,
            ),
            Verb::Stop => (
                self.tr("Arrêter ?", "Stop?"),
                Tone::Warning,
                ButtonStyle::Primary,
                Icon::Stop,
            ),
            _ => (
                self.tr("Redémarrer ?", "Restart?"),
                Tone::Warning,
                ButtonStyle::Primary,
                Icon::Restart,
            ),
        };
        let mut children = vec![text(question, TextStyle::Strong), muted(list)];
        if verb == Verb::Remove {
            children.push(muted(self.tr(
                "Les données hors volumes seront perdues.",
                "Data outside volumes will be lost.",
            )));
        }
        children.push(row(vec![
            action(
                "ask-ok",
                icon,
                self.tr("Confirmer", "Confirm"),
                style,
                false,
            ),
            action(
                "ask-cancel",
                Icon::Close,
                self.tr("Annuler", "Cancel"),
                ButtonStyle::Secondary,
                false,
            ),
        ]));
        View::Notice { tone, children }
    }

    fn group_view(&self, group: &[&Container]) -> View {
        let project = &group[0].project;
        let closed = self.list.closed.contains(project);
        // Compteurs du projet entier, même si une recherche n'en montre qu'une partie.
        let all: Vec<&Container> = self
            .containers
            .iter()
            .filter(|c| c.project == *project)
            .collect();
        let up = all.iter().filter(|c| c.is_up()).count();
        let problems = all.iter().filter(|c| c.has_problem()).count();
        let mut start = vec![
            action(
                format!("group-toggle:{project}"),
                if closed {
                    Icon::ChevronRight
                } else {
                    Icon::ChevronDown
                },
                if closed {
                    self.tr("Déplier", "Expand")
                } else {
                    self.tr("Replier", "Collapse")
                },
                ButtonStyle::Ghost,
                true,
            ),
            View::Icon {
                icon: if project.is_empty() {
                    Icon::Container
                } else {
                    Icon::Layers
                },
                tone: Tone::Neutral,
            },
            text(
                if project.is_empty() {
                    self.tr("Sans projet", "No project")
                } else {
                    project
                },
                TextStyle::Strong,
            ),
            text(
                format!("{up}/{} {}", all.len(), self.tr("en marche", "running")),
                TextStyle::Caption,
            ),
        ];
        if problems > 0 {
            start.push(status(
                if self.english {
                    format!("{problems} problem{}", if problems > 1 { "s" } else { "" })
                } else {
                    format!("{problems} problème{}", if problems > 1 { "s" } else { "" })
                },
                Tone::Error,
            ));
        }
        let mut children = vec![View::Bar {
            start,
            end: Vec::new(),
        }];
        if !closed {
            let column = |title: &str, width| GridColumn {
                title: title.into(),
                width,
            };
            children.push(View::Grid {
                id: format!("group:{project}"),
                columns: vec![
                    column(self.tr("Nom", "Name"), 6),
                    column(self.tr("État", "State"), 4),
                    column(self.tr("Processeur", "CPU"), 4),
                    column(self.tr("Mémoire", "Memory"), 3),
                    column("Ports", 4),
                    column("", 5),
                ],
                rows: group.iter().map(|c| self.container_row(c)).collect(),
                check_all: Some(group.iter().all(|c| self.list.checked.contains(&c.id))),
            });
        }
        card(children)
    }

    fn container_row(&self, c: &Container) -> GridRow {
        let state = if self.is_busy(&c.id) {
            status(self.tr("En cours…", "Working…"), Tone::Info)
        } else {
            let (label, tone) = self.state_of(c);
            status(label, tone)
        };
        let sample = self
            .list
            .live
            .samples
            .get(&c.id)
            .filter(|_| c.state == "running");
        let cpu = match sample.and_then(|s| s.cpu.last().map(|last| (s, *last))) {
            Some((sample, last)) => View::Wrap {
                children: vec![
                    View::Sparkline {
                        values: sample.cpu.clone(),
                        // Au moins 10 % de haut : un conteneur au repos reste une ligne basse.
                        max: 100,
                        tone: Tone::Info,
                    },
                    caption(self.percent(last)),
                ],
            },
            None => caption("—"),
        };
        let memory = match sample.and_then(|s| Some((s, s.memory?))) {
            // Sans limite connue, une jauge vide dirait « presque rien ».
            Some((sample, _)) if sample.estimated => caption(memory_text(sample)),
            Some((sample, _)) => {
                let percent = sample.memory_percent();
                View::Lines {
                    children: vec![
                        caption(memory_text(sample)),
                        View::Meter {
                            value: percent,
                            tone: match percent {
                                90.. => Tone::Error,
                                75.. => Tone::Warning,
                                _ => Tone::Success,
                            },
                        },
                    ],
                }
            }
            None => caption("—"),
        };
        GridRow {
            id: c.id.clone(),
            cells: vec![
                View::Lines {
                    children: vec![
                        text(c.name.clone(), TextStyle::Strong),
                        text(c.image.clone(), TextStyle::MonoCaption),
                    ],
                },
                View::Lines {
                    children: vec![state, caption(self.since(c))],
                },
                cpu,
                memory,
                caption(c.ports.clone()),
                View::Wrap {
                    children: self.row_actions(c),
                },
            ],
            selected: false,
            checked: Some(self.list.checked.contains(&c.id)),
        }
    }

    fn row_actions(&self, c: &Container) -> Vec<View> {
        let enabled = !self.is_busy(&c.id);
        let one = |word: &str, icon, label: &str, style| View::Action {
            id: format!("do:{word}:{}", c.id),
            icon,
            label: label.into(),
            style,
            compact: true,
            enabled,
        };
        let secondary = ButtonStyle::Secondary;
        let logs = one("logs", Icon::Log, self.tr("Journal", "Log"), secondary);
        if !c.is_up() {
            return vec![
                one(
                    "start",
                    Icon::Play,
                    self.tr("Démarrer", "Start"),
                    ButtonStyle::Primary,
                ),
                logs,
                one(
                    "remove",
                    Icon::Trash,
                    self.tr("Supprimer", "Remove"),
                    ButtonStyle::Danger,
                ),
            ];
        }
        let mut out = Vec::new();
        if c.state == "running" {
            out.push(one("shell", Icon::Terminal, "Shell", secondary));
        }
        out.push(logs);
        out.push(one(
            "restart",
            Icon::Restart,
            self.tr("Redémarrer", "Restart"),
            secondary,
        ));
        out.push(one(
            "stop",
            Icon::Stop,
            self.tr("Arrêter", "Stop"),
            secondary,
        ));
        out
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sshrust_plugin_sdk::Plugin;
    use sshrust_plugin_sdk::api::{Event, Permission, Response};

    pub(crate) fn container(
        id: &str,
        name: &str,
        state: &str,
        status: &str,
        project: &str,
    ) -> Value {
        serde_json::json!({
            "Id": id, "Names": [format!("/{name}")], "Image": format!("{name}:1"),
            "State": state, "Status": status, "Ports": [],
            "Labels": {"com.docker.compose.project": project},
        })
    }

    fn fleet() -> Value {
        serde_json::json!([
            container("w1", "web", "running", "Up 2 hours (healthy)", "shop"),
            container("a1", "api", "running", "Up 3 minutes (unhealthy)", "shop"),
            container("b1", "backup", "exited", "Exited (0) 3 days ago", ""),
            container("j1", "job", "exited", "Exited (1) About an hour ago", ""),
        ])
    }

    pub(crate) fn calls(response: &Response) -> Vec<(String, String)> {
        response
            .requests
            .iter()
            .filter_map(|r| match r {
                Request::Docker {
                    id, method, path, ..
                } => Some((id.clone(), format!("{method} {path}"))),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn timer(response: &Response) -> Option<u32> {
        response.requests.iter().find_map(|r| match r {
            Request::Timer { seconds, .. } => Some(*seconds),
            _ => None,
        })
    }

    pub(crate) fn reply(plugin: &mut DockerPlugin, id: &str, status: u16, body: &str) -> Response {
        plugin.handle(Event::DockerReply {
            id: id.into(),
            status,
            body: body.into(),
        })
    }

    pub(crate) fn ui(plugin: &mut DockerPlugin, event: UiEvent) -> Response {
        plugin.handle(Event::Ui(event))
    }

    pub(crate) fn click(plugin: &mut DockerPlugin, id: &str) -> Response {
        ui(plugin, UiEvent::Click { id: id.into() })
    }

    /// Plugin ouvert, et la réponse à la première liste.
    pub(crate) fn opened(list: &Value) -> (DockerPlugin, Response) {
        let mut plugin = DockerPlugin {
            tab: Tab::Containers,
            ..DockerPlugin::default()
        };
        plugin.handle(Event::Init {
            api: "0.5".into(),
            lang: "fr".into(),
            granted: vec![Permission::Docker],
            docker_hosts: vec![4],
        });
        let open = plugin.handle(Event::Open {
            section: "main".into(),
        });
        let id = calls(&open)[0].0.clone();
        let read = reply(&mut plugin, &id, 200, &list.to_string());
        (plugin, read)
    }

    pub(crate) fn page(response: &Response) -> String {
        serde_json::to_string(response.view.as_ref().expect("page")).unwrap()
    }

    fn stats(total: u64, system: u64) -> String {
        serde_json::json!({
            "cpu_stats": {"cpu_usage": {"total_usage": total}, "system_cpu_usage": system, "online_cpus": 4},
            "memory_stats": {"usage": 300, "limit": 1000, "stats": {"inactive_file": 100}},
            "networks": {"eth0": {"rx_bytes": 1500, "tx_bytes": 800}, "eth1": {"rx_bytes": 500, "tx_bytes": 0}},
            "blkio_stats": {"io_service_bytes_recursive": [
                {"op": "read", "value": 4000}, {"op": "Write", "value": 70}, {"op": "Sync", "value": 9}]},
        })
        .to_string()
    }

    #[test]
    fn live_usage_is_read_in_rounds_and_drawn_once_per_round() {
        let (mut plugin, read) = opened(&fleet());
        // Seuls les conteneurs en marche sont relevés.
        let first = calls(&read);
        assert_eq!(first.len(), 2, "{first:?}");
        assert!(first[0].1.contains("/containers/a1/stats?stream=false"));
        let half = reply(&mut plugin, &first[0].0, 200, &stats(1000, 100_000));
        assert!(half.view.is_none() && half.requests.is_empty());
        let end = reply(&mut plugin, &first[1].0, 200, &stats(1000, 100_000));
        assert_eq!(timer(&end), Some(FIRST_PERIOD));
        assert!(page(&end).contains("200 B"), "mémoire sans le cache");
        let sample = plugin.list.sample("a1").unwrap();
        assert_eq!((sample.network, sample.disk), ((2000, 800), (4000, 70)));

        let tick = plugin.handle(Event::Timer { id: "live".into() });
        let list = calls(&tick)[0].clone();
        assert_eq!(list.1, "GET /containers/json?all=1");
        let second = calls(&reply(&mut plugin, &list.0, 200, &fleet().to_string()));
        reply(&mut plugin, &second[0].0, 200, &stats(3500, 110_000));
        let end = reply(&mut plugin, &second[1].0, 200, &stats(1000, 110_000));
        // 2500 / 10000 × 4 cœurs = 100 %.
        assert!(page(&end).contains("100,0 %"), "{}", page(&end));
        assert_eq!(timer(&end), Some(PERIOD));

        // « Direct » coupé : plus rien ne part, même si une minuterie arrive encore.
        ui(
            &mut plugin,
            UiEvent::Toggle {
                id: "live".into(),
                value: false,
            },
        );
        let late = plugin.handle(Event::Timer { id: "live".into() });
        assert!(late.requests.is_empty());
    }

    #[test]
    fn a_lost_connection_stops_the_rounds() {
        let (mut plugin, read) = opened(&fleet());
        for (id, _) in calls(&read) {
            plugin.handle(Event::DockerEnd {
                id,
                error: Some("closed".into()),
            });
        }
        let tick = plugin.handle(Event::Timer { id: "live".into() });
        let failed = plugin.handle(Event::DockerEnd {
            id: calls(&tick)[0].0.clone(),
            error: Some("connection lost".into()),
        });
        // Aucune nouvelle demande : SSHRUST ne redemande pas un mot de passe en boucle.
        assert!(failed.requests.is_empty());
        assert!(page(&failed).contains("connection lost"));
    }

    #[test]
    fn search_filters_and_groups_choose_what_is_shown() {
        let (mut plugin, read) = opened(&fleet());
        let all = page(&read);
        assert!(all.find("shop").unwrap() < all.find("Sans projet").unwrap());
        assert!(all.contains("1 problème") && all.contains("code 1 · il y a 1 h"));
        let problems = ui(
            &mut plugin,
            UiEvent::Select {
                id: "filter".into(),
                value: "problems".into(),
            },
        );
        let names = |p: &DockerPlugin| -> Vec<String> {
            p.shown().into_iter().map(|c| c.name.clone()).collect()
        };
        assert_eq!(names(&plugin), ["api", "job"]);
        assert!(!page(&problems).contains("backup"));
        let typed = ui(
            &mut plugin,
            UiEvent::Input {
                id: "search".into(),
                value: " JO".into(),
            },
        );
        assert_eq!(names(&plugin), ["job"]);
        // La valeur du champ ne suit pas la frappe (sinon des lettres se perdraient).
        assert!(page(&typed).contains(r#""type":"search","id":"search","value":"""#));
        let closed = click(&mut plugin, "group-toggle:");
        assert!(!page(&closed).contains(r#""type":"grid""#));
    }

    #[test]
    fn several_containers_are_driven_after_a_confirmation() {
        let (mut plugin, _) = opened(&fleet());
        ui(
            &mut plugin,
            UiEvent::Check {
                id: "group:shop".into(),
                row: String::new(),
                value: true,
            },
        );
        let checked = ui(
            &mut plugin,
            UiEvent::Check {
                id: "group:".into(),
                row: "b1".into(),
                value: true,
            },
        );
        let bar = page(&checked);
        assert!(bar.contains("3 sélectionnés") && bar.contains("Arrêter (2)"));
        assert!(
            bar.contains("Supprimer (1)"),
            "jamais un conteneur en marche"
        );
        let asked = click(&mut plugin, "bulk-stop");
        assert!(calls(&asked).is_empty() && page(&asked).contains("web, api"));
        let go = calls(&click(&mut plugin, "ask-ok"));
        assert_eq!(go[0].1, "POST /containers/w1/stop");
        assert_eq!(go.len(), 2);
        assert!(reply(&mut plugin, &go[0].0, 204, "").requests.is_empty());
        let end = reply(&mut plugin, &go[1].0, 500, r#"{"message":"boom"}"#);
        assert!(page(&end).contains("api : HTTP 500 : boom"));
        // La liste est relue sans effacer l'erreur.
        let list = calls(&end)[0].0.clone();
        let read = reply(&mut plugin, &list, 200, &fleet().to_string());
        assert!(page(&read).contains("boom"));
    }

    #[test]
    fn a_row_button_only_drives_a_listed_container() {
        let (mut plugin, _) = opened(&fleet());
        assert!(click(&mut plugin, "do:start:../../etc").requests.is_empty());
        let start = calls(&click(&mut plugin, "do:start:b1"));
        assert_eq!(start[0].1, "POST /containers/b1/start");
        // Deux clics rapides = une seule demande.
        assert!(click(&mut plugin, "do:start:b1").requests.is_empty());
        assert!(click(&mut plugin, "do:remove:j1").requests.is_empty());
        let removed = calls(&click(&mut plugin, "ask-ok"));
        assert_eq!(removed[0].1, "DELETE /containers/j1");
        let shell = click(&mut plugin, "do:shell:w1");
        assert!(matches!(
            &shell.requests[0],
            Request::DockerShell { container, .. } if container == "web"
        ));
    }

    #[test]
    fn a_huge_fleet_stays_under_the_page_limits() {
        let list: Vec<Value> = (0..600)
            .map(|i| {
                let project = format!("p{}", i / 3);
                container(
                    &format!("c{i}"),
                    &format!("n{i}"),
                    "running",
                    "Up 1 day",
                    &project,
                )
            })
            .collect();
        let (_, read) = opened(&Value::Array(list));
        let (count, depth) = read.view.as_ref().unwrap().size();
        assert!(
            count < 5000 && depth < 32,
            "{count} éléments, profondeur {depth}"
        );
        assert!(page(&read).contains("150 conteneurs affichés sur 600"));
        assert_eq!(calls(&read).len(), PARALLEL);
    }

    #[test]
    fn docker_states_and_durations_are_understood() {
        for (docker, french) in [
            ("2 hours", "2 h"),
            ("About a minute", "1 min"),
            ("Less than a second", "moins d’une seconde"),
            ("5 weeks", "5 sem."),
            ("bizarre", "bizarre"),
        ] {
            assert_eq!(french_duration(docker), french);
        }
        let list = crate::containers(&serde_json::json!([
            container("a", "a", "exited", "Exited (137) 2 days ago", ""),
            container("b", "b", "restarting", "Restarting (1) 3 seconds ago", ""),
            container(
                "c",
                "c",
                "running",
                "Up 1 second (health: starting)",
                "Mauvais Nom"
            ),
        ]));
        assert!(!list[0].has_problem() && list[1].has_problem());
        assert_eq!(list[2].health(), Health::Starting);
        assert_eq!(list[2].project, "", "nom de projet invalide écarté");
    }
}
