//! Fiche d'un conteneur : journal (recherche, filtres, pause), état, variables masquées,
//! montages, réseau, processus, réglages.

use std::collections::BTreeSet;

use roselet_plugin_sdk::api::{
    ButtonStyle, GridColumn, GridRow, Icon, Request, TabItem, TextStyle, Tone, UiEvent, View,
};
use roselet_plugin_sdk::view::{card, muted, row, text};
use serde_json::{Value, json};

use crate::containers::memory_text;
use crate::form::{self, Field, Form, RESTARTS};
use crate::{
    Container, DockerPlugin, action, caption, is_container_ref, is_safe_name, short, size, status,
};

/// Lignes de journal gardées à l'écran.
pub const MAX_LOG_LINES: usize = 500;
/// Lignes demandées au démarrage d'un suivi de journal.
pub const LOG_TAILS: [u32; 4] = [100, 200, 500, 50];
/// Lignes au plus dans les tableaux de la fiche.
const MAX_ROWS: usize = 200;
/// Caractères au plus par texte : Roselet arrête un plugin qui en dessine un trop long.
const MAX_TEXT: usize = 4000;
const MASK: &str = "••••••••";
const STREAMS: [&str; 3] = ["stdout + stderr", "stdout", "stderr"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Pane {
    #[default]
    Log,
    Overview,
    Env,
    Mounts,
    Network,
    Processes,
    Settings,
}

impl Pane {
    const ALL: [Pane; 7] = [
        Self::Log,
        Self::Overview,
        Self::Env,
        Self::Mounts,
        Self::Network,
        Self::Processes,
        Self::Settings,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::Overview => "overview",
            Self::Env => "env",
            Self::Mounts => "mounts",
            Self::Network => "network",
            Self::Processes => "processes",
            Self::Settings => "settings",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Log {
    pub lines: Vec<String>,
    /// Suivi en cours (identifiant de la demande).
    pub following: Option<String>,
    /// Le suivi s'est terminé tout seul (conteneur arrêté).
    ended: bool,
    /// Fin de ligne reçue sans saut de ligne (attend la suite).
    partial: String,
    search: Field,
    /// Seulement les alertes et les erreurs.
    alerts: bool,
    stream: usize,
    tail: u32,
    times: bool,
    /// Affichage en pause : lignes figées et nombre reçu depuis.
    frozen: Option<(Vec<String>, usize)>,
}

impl Default for Log {
    fn default() -> Self {
        Self {
            lines: Vec::new(),
            following: None,
            ended: false,
            partial: String::new(),
            search: Field::default(),
            alerts: false,
            stream: 0,
            tail: LOG_TAILS[1],
            times: false,
            frozen: None,
        }
    }
}

impl Log {
    pub(crate) fn push(&mut self, data: &str) {
        let mut text = std::mem::take(&mut self.partial);
        text.push_str(data);
        let mut lines: Vec<&str> = text.split('\n').collect();
        self.partial = lines.pop().unwrap_or_default().to_owned();
        if self.partial.len() > 4 * MAX_TEXT {
            // Ligne sans fin : le début suffit, la suite ne doit pas s'accumuler.
            self.partial = clip(&self.partial);
        }
        if let Some((_, count)) = &mut self.frozen {
            *count += lines.len();
        }
        self.lines.extend(lines.into_iter().map(clean_line));
        let extra = self.lines.len().saturating_sub(MAX_LOG_LINES);
        self.lines.drain(..extra);
    }

    pub(crate) fn end(&mut self, error: Option<&str>) {
        self.following = None;
        self.ended = error.is_none();
        if !self.partial.is_empty() {
            let last = std::mem::take(&mut self.partial);
            self.lines.push(clean_line(&last));
        }
        if let Some(error) = error {
            self.lines.push(format!("[{error}]"));
        }
    }

    pub(crate) fn all(&self) -> &[String] {
        self.frozen.as_ref().map_or(&self.lines, |(lines, _)| lines)
    }

    /// Lignes qui passent la recherche et le filtre.
    fn matching(&self) -> Vec<String> {
        let wanted = self.search.get().to_lowercase();
        self.all()
            .iter()
            .filter(|line| {
                if wanted.is_empty() && !self.alerts {
                    return true;
                }
                let line = line.to_lowercase();
                line.contains(&wanted) && (!self.alerts || is_alert(&line))
            })
            .cloned()
            .collect()
    }
}

/// Ligne (en minuscules) qui parle d'une alerte ou d'une erreur.
fn is_alert(line: &str) -> bool {
    [
        "error",
        "erreur",
        "warn",
        "fatal",
        "panic",
        "exception",
        "critical",
        "fail",
        "denied",
    ]
    .iter()
    .any(|word| line.contains(word))
}

fn clip(text: &str) -> String {
    text.chars().take(MAX_TEXT).collect()
}

/// Ligne sans séquences de couleur ni caractères de contrôle.
fn clean_line(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().take(MAX_TEXT).peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' if chars.peek() == Some(&'[') => {
                chars.next();
                // Fin d'une séquence CSI : premier caractère entre « @ » et « ~ ».
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Ce que dit `GET /containers/{id}/json`, prêt à afficher.
#[derive(Debug, Clone, Default)]
pub struct Info {
    pub image: String,
    image_id: String,
    command: String,
    created: String,
    started: String,
    finished: String,
    exit_code: i64,
    oom: bool,
    error: String,
    restarts: u64,
    user: String,
    folder: String,
    /// Dernière sortie du contrôle de santé.
    health: String,
    env: Vec<(String, String)>,
    labels: Vec<(String, String)>,
    /// Type, source, destination, écriture permise.
    mounts: Vec<[String; 4]>,
    /// Nom, adresse, passerelle, alias.
    networks: Vec<[String; 4]>,
    network_mode: String,
    ports: Vec<[String; 2]>,
    host: Value,
}

impl Info {
    pub fn read(json: &Value) -> Self {
        let string = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let config = &json["Config"];
        let state = &json["State"];
        let pairs = |list: &Value| -> Vec<(String, String)> {
            list.as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| (k.clone(), string(v)))
                .collect()
        };
        let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
        let mut words = list(&config["Entrypoint"]);
        words.extend(list(&config["Cmd"]));
        let mut env: Vec<(String, String)> = list(&config["Env"])
            .iter()
            .filter_map(Value::as_str)
            .map(|v| v.split_once('=').unwrap_or((v, "")))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        env.sort();
        let mut ports = Vec::new();
        for (container, hosts) in json["NetworkSettings"]["Ports"]
            .as_object()
            .into_iter()
            .flatten()
        {
            let published: Vec<String> = list(hosts)
                .iter()
                .map(|h| {
                    let ip = string(&h["HostIp"]);
                    let port = string(&h["HostPort"]);
                    if ip.contains(':') {
                        format!("[{ip}]:{port}")
                    } else {
                        format!("{ip}:{port}")
                    }
                })
                .collect();
            ports.push([container.clone(), published.join(", ")]);
        }
        Self {
            image: string(&config["Image"]),
            image_id: string(&json["Image"]),
            command: form::join_command(&Value::Array(words)),
            created: date(&json["Created"]),
            started: date(&state["StartedAt"]),
            finished: date(&state["FinishedAt"]),
            exit_code: state["ExitCode"].as_i64().unwrap_or(0),
            oom: state["OOMKilled"].as_bool().unwrap_or(false),
            error: string(&state["Error"]),
            restarts: json["RestartCount"].as_u64().unwrap_or(0),
            user: string(&config["User"]),
            folder: string(&config["WorkingDir"]),
            health: list(&state["Health"]["Log"])
                .last()
                .map(|l| clean_line(string(&l["Output"]).trim()))
                .unwrap_or_default()
                .chars()
                .take(400)
                .collect(),
            env,
            labels: pairs(&config["Labels"]),
            mounts: list(&json["Mounts"])
                .iter()
                .map(|m| {
                    let name = string(&m["Name"]);
                    [
                        string(&m["Type"]),
                        if name.is_empty() {
                            string(&m["Source"])
                        } else {
                            name
                        },
                        string(&m["Destination"]),
                        m["RW"].as_bool().unwrap_or(true).to_string(),
                    ]
                })
                .collect(),
            networks: json["NetworkSettings"]["Networks"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(name, n)| {
                    let aliases: Vec<String> = list(&n["Aliases"]).iter().map(string).collect();
                    [
                        name.clone(),
                        string(&n["IPAddress"]),
                        string(&n["Gateway"]),
                        aliases.join(", "),
                    ]
                })
                .collect(),
            network_mode: string(&json["HostConfig"]["NetworkMode"]),
            ports,
            host: json["HostConfig"].clone(),
        }
    }

    fn restart(&self) -> &str {
        self.host["RestartPolicy"]["Name"]
            .as_str()
            .filter(|r| !r.is_empty())
            .unwrap_or("no")
    }
}

/// « 2026-12-25T14:32:08.123Z » → « 2026-12-25 14:32:08 UTC » ; vide si jamais arrivé.
pub(crate) fn date(value: &Value) -> String {
    let text = value.as_str().unwrap_or_default();
    if text.starts_with("0001-") {
        return String::new();
    }
    match (text.get(..10), text.get(11..19)) {
        (Some(day), Some(time)) => {
            let zone = if text.ends_with('Z') { " UTC" } else { "" };
            format!("{day} {time}{zone}")
        }
        _ => text.to_owned(),
    }
}

/// Processus : utilisateur, numéro, processeur, mémoire, commande.
fn processes(json: &Value) -> Vec<[String; 5]> {
    let titles: Vec<&str> = json["Titles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let column = |names: &[&str]| titles.iter().position(|t| names.contains(t));
    // Les titres changent avec le `ps` du serveur.
    let wanted = [
        column(&["USER", "UID"]),
        column(&["PID"]),
        column(&["%CPU", "C"]),
        column(&["%MEM"]),
        column(&["COMMAND", "CMD"]),
    ];
    json["Processes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|line| {
            wanted.map(|i| {
                i.and_then(|i| line[i].as_str())
                    .map(clean_line)
                    .unwrap_or_default()
            })
        })
        .collect()
}

#[derive(Debug, Clone, Default)]
pub struct Detail {
    pub id: String,
    /// Dernier état connu (la liste peut ne plus le montrer).
    pub known: Option<Container>,
    /// Action qui attend un second clic : `remove` ou `kill`.
    pub confirm: Option<&'static str>,
    pub log: Log,
    pub info: Option<Info>,
    pane: Pane,
    /// Variables affichées en clair ; rien au départ.
    clear: BTreeSet<String>,
    processes: Option<Vec<[String; 5]>>,
    name: Field,
    memory: Field,
    cpus: Field,
    restart: String,
}

impl Detail {
    pub fn new(id: String, known: Option<Container>) -> Self {
        Self {
            id,
            known,
            ..Self::default()
        }
    }

    /// Réglage tapé, pas encore appliqué.
    pub(crate) fn is_typing(&self) -> bool {
        [&self.name, &self.memory, &self.cpus]
            .iter()
            .any(|field| field.is_changed())
    }

    /// Nouvel état lu : les champs des réglages ne changent que si le serveur a changé.
    fn set_info(&mut self, json: &Value) {
        let info = Info::read(json);
        let old = self.info.as_ref();
        let name = json["Name"]
            .as_str()
            .unwrap_or_default()
            .trim_start_matches('/');
        if old.is_none() || self.known.as_ref().is_some_and(|k| k.name != name) {
            self.name = Field::new(name);
        }
        let memory = |i: &Info| form::memory_text(i.host["Memory"].as_i64().unwrap_or(0));
        if old.map(memory) != Some(memory(&info)) {
            self.memory = Field::new(memory(&info));
        }
        let cpus = |i: &Info| form::cpus_text(&i.host);
        if old.map(cpus) != Some(cpus(&info)) {
            self.cpus = Field::new(cpus(&info));
        }
        if old.map(Info::restart) != Some(info.restart()) {
            self.restart = info.restart().to_owned();
        }
        if let Some(known) = &mut self.known {
            known.name = name.to_owned();
        }
        self.info = Some(info);
    }

    /// L'onglet quitte l'écran : les champs reviendront avec leur texte, les variables
    /// masquées.
    fn park(&mut self) {
        self.clear.clear();
        for field in [
            &mut self.log.search,
            &mut self.name,
            &mut self.memory,
            &mut self.cpus,
        ] {
            field.park();
        }
    }
}

impl DockerPlugin {
    pub(crate) fn stop_following(&mut self) -> Vec<Request> {
        let log = self.detail.as_mut().and_then(|d| d.log.following.take());
        log.map(|id| Request::DockerCancel { id })
            .into_iter()
            .chain(self.stop_events())
            .collect()
    }

    pub(crate) fn open_container(&mut self, id: String) -> Vec<Request> {
        self.list.hide();
        let mut requests = self.stop_following();
        let known = self.containers.iter().find(|c| c.id == id).cloned();
        self.detail = Some(Detail::new(id, known));
        requests.extend(self.follow_logs());
        requests.extend(self.inspect());
        requests.extend(self.start_round());
        requests
    }

    fn inspect(&mut self) -> Option<Request> {
        let id = self.detail.as_ref()?.id.clone();
        self.call("inspect", "GET", format!("/containers/{id}/json"))
    }

    /// Relit la fiche : état, et processus s'ils sont affichés.
    pub(crate) fn refresh_detail(&mut self) -> Vec<Request> {
        let mut requests: Vec<Request> = self.inspect().into_iter().collect();
        if self
            .detail
            .as_ref()
            .is_some_and(|d| d.pane == Pane::Processes)
        {
            requests.extend(self.read_processes());
        }
        requests
    }

    /// Action réussie : fiche relue, et journal repris s'il s'était arrêté avec le conteneur.
    pub(crate) fn after_action(&mut self) -> Vec<Request> {
        let mut requests = self.refresh_detail();
        if self.detail.as_ref().is_some_and(|d| d.log.ended) {
            requests.extend(self.follow_logs());
        }
        requests
    }

    fn read_processes(&mut self) -> Option<Request> {
        let detail = self.detail.as_ref()?;
        if detail.known.as_ref().is_none_or(|k| !k.is_up()) {
            return None;
        }
        let path = format!("/containers/{}/top?ps_args=aux", detail.id);
        self.call("top", "GET", path)
    }

    pub(crate) fn follow_logs(&mut self) -> Option<Request> {
        let host = self.host?;
        self.seq += 1;
        let stream = format!("logs-{}", self.seq);
        let detail = self.detail.as_mut()?;
        let log = &mut detail.log;
        log.lines.clear();
        log.partial.clear();
        log.frozen = None;
        log.ended = false;
        log.following = Some(stream.clone());
        let (out, err) = [(1, 1), (1, 0), (0, 1)][log.stream];
        Some(Request::DockerStream {
            id: stream,
            host,
            post: false,
            path: format!(
                "/containers/{}/logs?follow=1&stdout={out}&stderr={err}&tail={}&timestamps={}",
                detail.id,
                log.tail,
                u8::from(log.times)
            ),
        })
    }

    /// Suit de nouveau le journal, avec les choix actuels.
    fn restart_logs(&mut self) -> Vec<Request> {
        let mut requests = self.stop_following();
        requests.extend(self.follow_logs());
        requests
    }

    /// Morceau de journal ; `true` si la page a changé.
    pub(crate) fn on_data(&mut self, id: &str, data: &str) -> bool {
        let Some(detail) = &mut self.detail else {
            return false;
        };
        if detail.log.following.as_deref() != Some(id) {
            return false;
        }
        detail.log.push(data);
        detail.pane == Pane::Log && self.form.is_none()
    }

    /// Fin d'un suivi ; `false` si la demande n'en était pas un.
    pub(crate) fn logs_ended(&mut self, id: &str, error: Option<&str>) -> bool {
        match &mut self.detail {
            Some(detail) if detail.log.following.as_deref() == Some(id) => {
                detail.log.end(error);
                true
            }
            _ => false,
        }
    }

    /// Événements des champs et des onglets de la fiche ; `None` = pas pour elle.
    pub(crate) fn detail_ui(&mut self, event: &UiEvent) -> Option<Vec<Request>> {
        let english = self.english;
        let detail = self.detail.as_mut()?;
        match event {
            UiEvent::Select { id, value } if id == "pane" => {
                let pane = Pane::ALL.into_iter().find(|p| p.id() == value)?;
                detail.park();
                detail.pane = pane;
                detail.confirm = None;
                Some(match pane {
                    Pane::Processes => self.read_processes().into_iter().collect(),
                    _ => Vec::new(),
                })
            }
            UiEvent::Select { id, value } if id == "log-stream" => {
                detail.log.stream = STREAMS.iter().position(|s| s == value)?;
                Some(self.restart_logs())
            }
            UiEvent::Select { id, value } if id == "log-tail" => {
                let wanted = value.split(' ').next()?.parse::<u32>().ok()?;
                detail.log.tail = LOG_TAILS.into_iter().find(|t| *t == wanted)?;
                Some(self.restart_logs())
            }
            UiEvent::Select { id, value } if id == "log-level" => {
                detail.log.alerts = value == level_label(english, true);
                Some(Vec::new())
            }
            UiEvent::Select { id, value } if id == "restart" => {
                detail.restart = (*RESTARTS.iter().find(|r| *r == value)?).to_owned();
                Some(Vec::new())
            }
            UiEvent::Toggle { id, value } if id == "log-times" => {
                detail.log.times = *value;
                Some(self.restart_logs())
            }
            UiEvent::Input { id, value } => {
                match id.as_str() {
                    "log-search" => &mut detail.log.search,
                    "name" => &mut detail.name,
                    "memory" => &mut detail.memory,
                    "cpus" => &mut detail.cpus,
                    _ => return None,
                }
                .set(value);
                Some(Vec::new())
            }
            // Entrée fait réafficher la valeur du plugin : elle doit être à jour.
            UiEvent::Submit { id } if id == "log-search" => {
                detail.log.search.park();
                Some(Vec::new())
            }
            UiEvent::Submit { id } if id == "name" => {
                detail.name.park();
                Some(self.rename())
            }
            UiEvent::Submit { id } if matches!(id.as_str(), "memory" | "cpus") => {
                detail.memory.park();
                detail.cpus.park();
                Some(self.set_limits())
            }
            _ => None,
        }
    }

    pub(crate) fn container_action(&mut self, action: &str) -> Vec<Request> {
        let Some(detail) = &mut self.detail else {
            return Vec::new();
        };
        let id = detail.id.clone();
        if let Some(name) = action.strip_prefix("see:") {
            if !detail.clear.remove(name) {
                detail.clear.insert(name.to_owned());
            }
            return Vec::new();
        }
        let request = match action {
            "start" | "stop" | "restart" | "pause" | "unpause" => {
                detail.confirm = None;
                self.call("action", "POST", format!("/containers/{id}/{action}"))
            }
            "kill" | "remove" => {
                let word = if action == "kill" { "kill" } else { "remove" };
                if detail.confirm != Some(word) {
                    detail.confirm = Some(word);
                    return Vec::new();
                }
                if word == "kill" {
                    detail.confirm = None;
                    self.call("action", "POST", format!("/containers/{id}/kill"))
                } else {
                    self.call("remove", "DELETE", format!("/containers/{id}"))
                }
            }
            "see-all" => {
                detail.clear = match (&detail.info, detail.clear.is_empty()) {
                    (Some(info), true) => info.env.iter().map(|(name, _)| name.clone()).collect(),
                    _ => BTreeSet::new(),
                };
                None
            }
            "logs" => self.follow_logs(),
            "logs-stop" => return self.stop_following(),
            "logs-pause" => {
                detail.log.frozen = Some((detail.log.lines.clone(), 0));
                None
            }
            "logs-resume" => {
                detail.log.frozen = None;
                None
            }
            "logs-clear" => {
                detail.log.lines.clear();
                detail.log.frozen = None;
                None
            }
            "shell" => {
                return match detail.known.clone() {
                    Some(known) => self.shell(&known),
                    None => Vec::new(),
                };
            }
            "processes" => self.read_processes(),
            "rename" => return self.rename(),
            "limits" => return self.set_limits(),
            // L'état est relu : le formulaire part de ce que Docker dit maintenant.
            "edit" => self.call("form-inspect", "GET", format!("/containers/{id}/json")),
            _ => None,
        };
        request.into_iter().collect()
    }

    fn rename(&mut self) -> Vec<Request> {
        let Some(detail) = &self.detail else {
            return Vec::new();
        };
        let name = detail.name.get().to_owned();
        if !is_container_ref(&name) || name.len() < 2 {
            self.error = Some(
                self.tr(
                    "Nom : lettres, chiffres, « _ », « . » et « - », deux caractères au moins.",
                    "Name: letters, digits, \u{201c}_\u{201d}, \u{201c}.\u{201d} and \u{201c}-\u{201d}, at least two characters.",
                )
                .into(),
            );
            return Vec::new();
        }
        let path = format!("/containers/{}/rename?name={name}", detail.id);
        self.call("settings", "POST", path).into_iter().collect()
    }

    /// Limites changées sans recréer (`docker update`).
    fn set_limits(&mut self) -> Vec<Request> {
        let Some((detail, info)) = self
            .detail
            .as_ref()
            .and_then(|d| d.info.as_ref().map(|i| (d, i)))
        else {
            return Vec::new();
        };
        let limits = match form::limits(
            detail.memory.get(),
            detail.cpus.get(),
            &info.host,
            self.english,
        ) {
            Ok(limits) => limits,
            Err(errors) => {
                self.error = Some(errors.join("\n"));
                return Vec::new();
            }
        };
        // Pour `docker update`, 0 veut dire « ne pas toucher », pas « sans limite ».
        if limits.memory == Some(0) || limits.nano_cpus == Some(0) {
            self.error = Some(
                self.tr(
                    "Docker ne sait pas retirer une limite d'un conteneur existant : utilisez « Modifier et recréer ».",
                    "Docker cannot lift a limit from an existing container: use \u{201c}Edit and recreate\u{201d}.",
                )
                .into(),
            );
            return Vec::new();
        }
        let mut body = json!({});
        if let Some(memory) = limits.memory {
            body["Memory"] = json!(memory);
            body["MemorySwap"] = json!(limits.swap);
        }
        if let Some(nano) = limits.nano_cpus {
            // La limite garde son écriture d'origine : Docker refuse d'en changer.
            if info.host["CpuQuota"].as_i64().unwrap_or(0) > 0 {
                body["CpuPeriod"] = json!(100_000);
                body["CpuQuota"] = json!(nano / 10_000);
            } else {
                body["NanoCpus"] = json!(nano);
            }
        }
        if detail.restart != info.restart() {
            body["RestartPolicy"] = json!({"Name": detail.restart});
        }
        if body.as_object().is_some_and(|b| b.is_empty()) {
            self.notice = Some(self.tr("Rien à changer.", "Nothing to change.").into());
            return Vec::new();
        }
        let path = format!("/containers/{}/update", detail.id);
        self.call_with("settings", "POST", path, Some(body.to_string()))
            .into_iter()
            .collect()
    }

    /// Réponses propres à la fiche ; `None` = pas pour elle.
    pub(crate) fn detail_reply(&mut self, purpose: &str, json: &Value) -> Option<Vec<Request>> {
        match purpose {
            "inspect" => {
                if let Some(detail) = &mut self.detail
                    && json["Id"].as_str() == Some(detail.id.as_str())
                {
                    detail.set_info(json);
                }
                Some(Vec::new())
            }
            "top" => {
                if let Some(detail) = &mut self.detail {
                    detail.processes = Some(processes(json));
                }
                Some(Vec::new())
            }
            "settings" => {
                self.error = None;
                self.notice = Some(self.tr("Fait.", "Done.").into());
                let mut requests = self.refresh();
                requests.extend(self.inspect());
                Some(requests)
            }
            "form-inspect" => {
                self.pending_inspect = json.clone();
                let image = json["Image"].as_str().unwrap_or_default().to_owned();
                if !is_safe_name(&image) {
                    self.open_form(&Value::Null);
                    return Some(Vec::new());
                }
                let request = self.call("form-image", "GET", format!("/images/{image}/json"));
                Some(request.into_iter().collect())
            }
            "form-image" => {
                self.open_form(json);
                Some(Vec::new())
            }
            _ => None,
        }
    }

    /// Ouvre « Modifier et recréer » avec l'état lu juste avant.
    pub(crate) fn open_form(&mut self, image: &Value) {
        let inspect = std::mem::take(&mut self.pending_inspect);
        // La fiche a pu être fermée ou changée pendant la lecture.
        if self
            .detail
            .as_ref()
            .is_none_or(|d| Some(d.id.as_str()) != inspect["Id"].as_str())
        {
            return;
        }
        match Form::recreate(self.english, &inspect, image) {
            Ok(form) => {
                if let Some(detail) = &mut self.detail {
                    detail.park();
                }
                self.error = None;
                self.form = Some(form);
            }
            Err(reason) => self.error = Some(reason),
        }
    }

    pub(crate) fn detail_view(&self, detail: &Detail) -> Vec<View> {
        let known = detail.known.as_ref();
        let up = known.is_some_and(Container::is_up);
        let name = known.map_or_else(|| short(&detail.id).to_owned(), |c| c.name.clone());
        let (state, tone) = known.map_or(("?".into(), Tone::Neutral), |c| self.state_of(c));
        let mut head = vec![
            action(
                "close",
                Icon::Back,
                self.tr("Retour", "Back"),
                ButtonStyle::Secondary,
                true,
            ),
            text(name, TextStyle::Title),
            status(state, tone),
        ];
        if let Some(project) = known.map(|k| &k.project).filter(|p| !p.is_empty()) {
            head.push(View::Badge {
                text: project.clone(),
                tone: Tone::Accent,
            });
        }
        if let Some(known) = known {
            head.push(text(known.image.clone(), TextStyle::MonoCaption));
        }
        head.push(text(short(&detail.id), TextStyle::MonoCaption));

        let mut out = vec![View::Wrap { children: head }, self.actions(detail)];
        if let Some(word) = detail.confirm {
            out.push(self.confirm_view(word));
        }
        if up {
            out.push(self.usage(detail));
        }
        let count = |pane: Pane| {
            let info = detail.info.as_ref()?;
            Some(match pane {
                Pane::Env => info.env.len() as u32,
                Pane::Mounts => info.mounts.len() as u32,
                Pane::Network => info.networks.len() as u32,
                _ => return None,
            })
        };
        out.push(View::Tabs {
            id: "pane".into(),
            items: Pane::ALL
                .into_iter()
                .map(|pane| TabItem {
                    id: pane.id().into(),
                    label: match pane {
                        Pane::Log => self.tr("Journal", "Log"),
                        Pane::Overview => self.tr("Aperçu", "Overview"),
                        Pane::Env => "Variables",
                        Pane::Mounts => self.tr("Montages", "Mounts"),
                        Pane::Network => self.tr("Réseau", "Network"),
                        Pane::Processes => self.tr("Processus", "Processes"),
                        Pane::Settings => self.tr("Réglages", "Settings"),
                    }
                    .into(),
                    icon: None,
                    count: count(pane),
                })
                .collect(),
            selected: detail.pane.id().into(),
        });
        out.push(match (detail.pane, &detail.info) {
            (Pane::Log, _) => self.log_view(&detail.log),
            (Pane::Processes, _) => self.processes_view(detail, up),
            (_, None) => muted(self.tr("Chargement…", "Loading…")),
            (Pane::Overview, Some(info)) => self.overview(info, up),
            (Pane::Env, Some(info)) => self.env_view(info, &detail.clear),
            (Pane::Mounts, Some(info)) => self.mounts_view(info),
            (Pane::Network, Some(info)) => self.network_view(info),
            (Pane::Settings, Some(_)) => self.settings_view(detail),
        });
        out
    }

    fn actions(&self, detail: &Detail) -> View {
        let known = detail.known.as_ref();
        let up = known.is_some_and(Container::is_up);
        let state = known.map_or("", |k| k.state.as_str());
        let secondary = ButtonStyle::Secondary;
        let mut out = Vec::new();
        if self.is_busy(&detail.id) || self.waiting.contains_key("action") {
            return muted(self.tr("Action en cours…", "Working…"));
        }
        if state == "running" {
            out.push(action(
                "shell",
                Icon::Terminal,
                "Shell",
                ButtonStyle::Primary,
                false,
            ));
        }
        if up {
            let (id, icon, label) = if state == "paused" {
                ("unpause", Icon::Play, self.tr("Reprendre", "Resume"))
            } else {
                ("pause", Icon::Pause, self.tr("Pause", "Pause"))
            };
            for (id, icon, label) in [
                ("restart", Icon::Restart, self.tr("Redémarrer", "Restart")),
                ("stop", Icon::Stop, self.tr("Arrêter", "Stop")),
                (id, icon, label),
            ] {
                out.push(action(id, icon, label, secondary, false));
            }
            out.push(action(
                "kill",
                Icon::Close,
                self.tr("Tuer", "Kill"),
                ButtonStyle::Danger,
                false,
            ));
        } else {
            out.push(action(
                "start",
                Icon::Play,
                self.tr("Démarrer", "Start"),
                ButtonStyle::Primary,
                false,
            ));
            out.push(action(
                "remove",
                Icon::Trash,
                self.tr("Supprimer", "Remove"),
                ButtonStyle::Danger,
                false,
            ));
        }
        View::Wrap { children: out }
    }

    fn confirm_view(&self, word: &str) -> View {
        let (label, why) = if word == "kill" {
            (
                self.tr("Confirmer : tuer", "Confirm kill"),
                self.tr(
                    "Le conteneur est coupé net (SIGKILL), sans pouvoir enregistrer ce qu'il faisait. « Arrêter » lui en laisse le temps.",
                    "The container is cut off at once (SIGKILL), with no chance to save its work. \u{201c}Stop\u{201d} gives it time.",
                ),
            )
        } else {
            (
                self.tr("Confirmer la suppression", "Confirm removal"),
                self.tr(
                    "Le conteneur et ses données hors volumes seront supprimés.",
                    "The container and its data outside volumes will be removed.",
                ),
            )
        };
        View::Notice {
            tone: Tone::Error,
            children: vec![
                text(why, TextStyle::Body),
                row(vec![
                    action(word, Icon::Check, label, ButtonStyle::Danger, false),
                    action(
                        "cancel-remove",
                        Icon::Close,
                        self.tr("Annuler", "Cancel"),
                        ButtonStyle::Secondary,
                        false,
                    ),
                ]),
            ],
        }
    }

    /// Processeur, mémoire, réseau et disque du conteneur en marche.
    fn usage(&self, detail: &Detail) -> View {
        let sample = self.list.sample(&detail.id);
        let live = self.list.is_live();
        // La même courbe partout, vide au besoin : les quatre cartes ont la même hauteur.
        let tile =
            |label: &str, value: Option<String>, curve: Option<&Vec<u32>>, tone, hint: String| {
                card(vec![
                    caption(label),
                    View::Wrap {
                        children: vec![
                            text(value.unwrap_or_else(|| "—".into()), TextStyle::Strong),
                            View::Sparkline {
                                values: curve.cloned().unwrap_or_default(),
                                max: 100,
                                tone,
                            },
                        ],
                    },
                    caption(hint),
                ])
            };
        let cores = detail
            .info
            .as_ref()
            .map(|i| form::cpus_text(&i.host))
            .filter(|c| !c.is_empty());
        let both = |down: &str, up: &str, pair: Option<(u64, u64)>| match pair {
            Some((a, b)) => format!("{down} {} · {up} {}", size(a), size(b)),
            None => String::new(),
        };
        let mut out = vec![row(vec![
            tile(
                self.tr("Processeur", "CPU"),
                sample
                    .and_then(|s| s.cpu.last())
                    .map(|last| self.percent(*last)),
                sample.map(|s| &s.cpu),
                Tone::Info,
                match cores {
                    Some(cores) => {
                        format!("{cores} {}", self.tr("cœur(s) au plus", "core(s) at most"))
                    }
                    None => self
                        .tr("100 % = un cœur entier", "100 % = one full core")
                        .into(),
                },
            ),
            tile(
                self.tr("Mémoire", "Memory"),
                sample.map(memory_text),
                sample.map(|s| &s.memory_curve),
                Tone::Success,
                sample.map_or_else(String::new, |s| {
                    if s.memory.is_none() {
                        return self
                            .tr("non mesurée par ce serveur", "not measured by this server")
                            .into();
                    }
                    if s.estimated {
                        return self
                            .tr(
                                "estimée d'après ses processus",
                                "estimated from its processes",
                            )
                            .into();
                    }
                    format!(
                        "{} % {} {}",
                        s.memory_percent(),
                        self.tr("de", "of"),
                        size(s.limit)
                    )
                }),
            ),
            tile(
                self.tr("Réseau", "Network"),
                sample.map(|s| size(s.network.0 + s.network.1)),
                None,
                Tone::Info,
                both(
                    self.tr("reçu", "in"),
                    self.tr("envoyé", "out"),
                    sample.map(|s| s.network),
                ),
            ),
            tile(
                self.tr("Disque", "Disk"),
                sample.map(|s| size(s.disk.0 + s.disk.1)),
                None,
                Tone::Info,
                both(
                    self.tr("lu", "read"),
                    self.tr("écrit", "written"),
                    sample.map(|s| s.disk),
                ),
            ),
        ])];
        if !live {
            out.push(View::Toggle {
                id: "live".into(),
                label: self
                    .tr(
                        "Relevés en direct (coupés dans la liste)",
                        "Live usage (turned off in the list)",
                    )
                    .into(),
                value: false,
            });
        }
        View::Column { children: out }
    }

    fn log_view(&self, log: &Log) -> View {
        let lines = log.matching();
        let total = log.all().len();
        let select = |id: &str, options: Vec<String>, selected: String| View::Select {
            id: id.into(),
            options,
            selected: Some(selected),
        };
        let tail = |n: u32| format!("{n} {}", self.tr("lignes", "lines"));
        let mut tails = LOG_TAILS;
        tails.sort_unstable();
        let mut tools = vec![
            View::Search {
                id: "log-search".into(),
                value: log.search.shown().into(),
                placeholder: self.tr("Chercher dans le journal", "Search the log").into(),
            },
            select(
                "log-level",
                [false, true]
                    .map(|a| level_label(self.english, a).to_owned())
                    .to_vec(),
                level_label(self.english, log.alerts).to_owned(),
            ),
            select(
                "log-stream",
                STREAMS.map(str::to_owned).to_vec(),
                STREAMS[log.stream].to_owned(),
            ),
            select("log-tail", tails.map(tail).to_vec(), tail(log.tail)),
            View::Toggle {
                id: "log-times".into(),
                label: self.tr("Heures", "Times").into(),
                value: log.times,
            },
        ];
        let buttons = match (&log.following, &log.frozen) {
            (_, Some(_)) => vec![(
                "logs-resume",
                Icon::Play,
                self.tr("Reprendre l'affichage", "Resume the display"),
            )],
            (Some(_), None) => vec![
                (
                    "logs-pause",
                    Icon::Pause,
                    self.tr("Mettre l'affichage en pause", "Pause the display"),
                ),
                (
                    "logs-stop",
                    Icon::Stop,
                    self.tr("Arrêter le suivi", "Stop following"),
                ),
            ],
            (None, None) => vec![(
                "logs",
                Icon::Refresh,
                self.tr("Suivre le journal", "Follow the log"),
            )],
        };
        for (id, icon, label) in buttons {
            tools.push(action(id, icon, label, ButtonStyle::Secondary, true));
        }
        tools.push(action(
            "logs-clear",
            Icon::Trash,
            self.tr(
                "Vider l'affichage (rien n'est supprimé sur le serveur)",
                "Clear the display (nothing is removed on the server)",
            ),
            ButtonStyle::Secondary,
            true,
        ));

        let state = match (&log.frozen, &log.following) {
            (Some((_, new)), _) => status(
                format!(
                    "{} · {new} {}",
                    self.tr("En pause", "Paused"),
                    self.tr("ligne(s) reçue(s) depuis", "line(s) received since")
                ),
                Tone::Warning,
            ),
            (None, Some(_)) => status(self.tr("En direct", "Live"), Tone::Success),
            (None, None) => status(self.tr("Suivi arrêté", "Not following"), Tone::Neutral),
        };
        let shown = if lines.len() == total {
            format!("{total} {}", self.tr("lignes", "lines"))
        } else {
            format!(
                "{} / {total} {}",
                lines.len(),
                self.tr("lignes correspondent", "lines match")
            )
        };
        card(vec![
            View::Wrap { children: tools },
            row(vec![state, caption(shown)]),
            View::Log { lines },
        ])
    }

    pub(crate) fn pairs(&self, id: &str, rows: Vec<(String, View)>) -> View {
        View::Grid {
            id: id.into(),
            columns: vec![
                GridColumn {
                    title: self.tr("Propriété", "Property").into(),
                    width: 1,
                },
                GridColumn {
                    title: self.tr("Valeur", "Value").into(),
                    width: 3,
                },
            ],
            rows: rows
                .into_iter()
                .take(MAX_ROWS)
                .map(|(name, cell)| GridRow {
                    id: name.clone(),
                    cells: vec![caption(name), cell],
                    selected: false,
                    checked: None,
                })
                .collect(),
            check_all: None,
        }
    }

    /// Un tableau coupé le dit.
    pub(crate) fn cut(&self, grid: View, total: usize) -> View {
        if total <= MAX_ROWS {
            return grid;
        }
        View::Column {
            children: vec![
                grid,
                caption(if self.english {
                    format!("{MAX_ROWS} of {total} rows shown.")
                } else {
                    format!("{MAX_ROWS} lignes affichées sur {total}.")
                }),
            ],
        }
    }

    /// Tableau en lecture seule.
    fn lines(&self, id: &str, columns: &[(&str, u16)], rows: Vec<Vec<String>>) -> View {
        let total = rows.len();
        let grid = View::Grid {
            id: id.into(),
            columns: columns
                .iter()
                .map(|(title, width)| GridColumn {
                    title: (*title).into(),
                    width: *width,
                })
                .collect(),
            rows: rows
                .into_iter()
                .take(MAX_ROWS)
                .enumerate()
                .map(|(i, cells)| GridRow {
                    id: i.to_string(),
                    cells: cells
                        .into_iter()
                        .map(|c| {
                            text(
                                if c.is_empty() { "—".into() } else { clip(&c) },
                                TextStyle::Mono,
                            )
                        })
                        .collect(),
                    selected: false,
                    checked: None,
                })
                .collect(),
            check_all: None,
        };
        self.cut(grid, total)
    }

    fn overview(&self, info: &Info, up: bool) -> View {
        let mut out = Vec::new();
        let mut warn = |message: String| {
            out.push(View::Notice {
                tone: Tone::Error,
                children: vec![text(message, TextStyle::Body)],
            });
        };
        if info.oom {
            warn(
                self.tr(
                    "Tué par manque de mémoire. Une limite plus haute se règle dans « Réglages ».",
                    "Killed for lack of memory. A higher limit can be set in \u{201c}Settings\u{201d}.",
                )
                .into(),
            );
        }
        if !info.error.is_empty() {
            warn(info.error.clone());
        }
        let mono = |t: &str| text(clip(t), TextStyle::Mono);
        let mut rows = vec![
            ("Image", mono(&info.image)),
            (
                self.tr("Empreinte de l'image", "Image digest"),
                mono(short(&info.image_id)),
            ),
            (self.tr("Commande", "Command"), mono(&info.command)),
            (self.tr("Créé", "Created"), mono(&info.created)),
            (self.tr("Démarré", "Started"), mono(&info.started)),
        ];
        if !up && !info.finished.is_empty() {
            rows.push((
                self.tr("Arrêté", "Stopped"),
                mono(&format!("{} · code {}", info.finished, info.exit_code)),
            ));
        }
        rows.push((
            self.tr("Redémarrage", "Restart policy"),
            mono(&format!(
                "{} · {} {}",
                info.restart(),
                info.restarts,
                self.tr("redémarrage(s) automatique(s)", "automatic restart(s)")
            )),
        ));
        for (label, value) in [
            (self.tr("Utilisateur", "User"), &info.user),
            (
                self.tr("Dossier de travail", "Working folder"),
                &info.folder,
            ),
            (self.tr("Contrôle de santé", "Health check"), &info.health),
        ] {
            if !value.is_empty() {
                rows.push((label, mono(value)));
            }
        }
        out.push(
            self.pairs(
                "overview",
                rows.into_iter()
                    .filter(|(_, v)| !matches!(v, View::Text { text, .. } if text.is_empty()))
                    .map(|(k, v)| (k.to_owned(), v))
                    .collect(),
            ),
        );
        if !info.labels.is_empty() {
            out.push(text(
                format!(
                    "{} ({})",
                    self.tr("Étiquettes", "Labels"),
                    info.labels.len()
                ),
                TextStyle::Strong,
            ));
            out.push(
                self.lines(
                    "labels",
                    &[(self.tr("Nom", "Name"), 2), (self.tr("Valeur", "Value"), 3)],
                    info.labels
                        .iter()
                        .map(|(k, v)| vec![k.clone(), v.clone()])
                        .collect(),
                ),
            );
        }
        card(out)
    }

    fn env_view(&self, info: &Info, clear: &BTreeSet<String>) -> View {
        if info.env.is_empty() {
            return muted(self.tr("Aucune variable.", "No variable."));
        }
        let rows = info
            .env
            .iter()
            .take(MAX_ROWS)
            .map(|(name, value)| {
                let seen = clear.contains(name);
                GridRow {
                    id: name.clone(),
                    cells: vec![
                        text(name.clone(), TextStyle::Mono),
                        text(
                            if seen { clip(value) } else { MASK.into() },
                            TextStyle::Mono,
                        ),
                        action(
                            format!("see:{name}"),
                            Icon::Key,
                            if seen {
                                self.tr("Masquer", "Hide")
                            } else {
                                self.tr("Afficher", "Show")
                            },
                            ButtonStyle::Secondary,
                            true,
                        ),
                    ],
                    selected: false,
                    checked: None,
                }
            })
            .collect();
        let column = |title: &str, width| GridColumn {
            title: title.into(),
            width,
        };
        card(vec![
            View::Bar {
                start: vec![muted(self.tr(
                    "Valeurs masquées : elles contiennent souvent des mots de passe.",
                    "Values are masked: they often hold passwords.",
                ))],
                end: vec![action(
                    "see-all",
                    Icon::Key,
                    if clear.is_empty() {
                        self.tr("Tout afficher", "Show all")
                    } else {
                        self.tr("Tout masquer", "Hide all")
                    },
                    ButtonStyle::Secondary,
                    false,
                )],
            },
            self.cut(
                View::Grid {
                    id: "env".into(),
                    columns: vec![
                        column(self.tr("Nom", "Name"), 8),
                        column(self.tr("Valeur", "Value"), 13),
                        column("", 1),
                    ],
                    rows,
                    check_all: None,
                },
                info.env.len(),
            ),
        ])
    }

    fn mounts_view(&self, info: &Info) -> View {
        if info.mounts.is_empty() {
            return muted(self.tr(
                "Aucun montage : tout ce que ce conteneur écrit disparaît avec lui.",
                "No mount: whatever this container writes goes away with it.",
            ));
        }
        card(vec![
            self.lines(
                "mounts",
                &[
                    ("Type", 2),
                    ("Source", 8),
                    (self.tr("Dans le conteneur", "In the container"), 8),
                    (self.tr("Accès", "Access"), 3),
                ],
                info.mounts
                    .iter()
                    .map(|[kind, source, target, write]| {
                        let access = if write == "true" {
                            self.tr("lecture, écriture", "read, write")
                        } else {
                            self.tr("lecture seule", "read only")
                        };
                        vec![
                            kind.clone(),
                            source.clone(),
                            target.clone(),
                            access.to_owned(),
                        ]
                    })
                    .collect(),
            ),
        ])
    }

    fn network_view(&self, info: &Info) -> View {
        let mut out = vec![caption(format!(
            "{} : {}",
            self.tr("Mode", "Mode"),
            info.network_mode
        ))];
        if !info.networks.is_empty() {
            out.push(self.lines(
                "nets",
                &[
                    (self.tr("Réseau", "Network"), 3),
                    (self.tr("Adresse", "Address"), 2),
                    (self.tr("Passerelle", "Gateway"), 2),
                    ("Alias", 4),
                ],
                info.networks.iter().map(|n| n.to_vec()).collect(),
            ));
        }
        if !info.ports.is_empty() {
            out.push(self.lines(
                "ports",
                &[
                    (self.tr("Port du conteneur", "Container port"), 1),
                    (
                        self.tr("Publié sur le serveur", "Published on the server"),
                        3,
                    ),
                ],
                info.ports.iter().map(|p| p.to_vec()).collect(),
            ));
        }
        card(out)
    }

    fn processes_view(&self, detail: &Detail, up: bool) -> View {
        if !up {
            return muted(self.tr(
                "Le conteneur est arrêté : aucun processus.",
                "The container is stopped: no process.",
            ));
        }
        let Some(list) = &detail.processes else {
            return muted(self.tr("Chargement…", "Loading…"));
        };
        card(vec![
            View::Bar {
                start: vec![caption(format!(
                    "{} {}",
                    list.len(),
                    self.tr("processus", "process(es)")
                ))],
                end: vec![action(
                    "processes",
                    Icon::Refresh,
                    self.tr("Relire", "Read again"),
                    ButtonStyle::Secondary,
                    true,
                )],
            },
            self.lines(
                "top",
                &[
                    (self.tr("Utilisateur", "User"), 2),
                    ("PID", 2),
                    ("CPU %", 1),
                    ("MEM %", 1),
                    (self.tr("Commande", "Command"), 10),
                ],
                list.iter().map(|p| p.to_vec()).collect(),
            ),
        ])
    }

    fn settings_view(&self, detail: &Detail) -> View {
        let busy = self.waiting.contains_key("settings");
        let field = |label: &str, input: View| View::Column {
            children: vec![caption(label), input],
        };
        let save = |id: &str, label: &str| View::Action {
            id: id.into(),
            icon: Icon::Check,
            label: label.into(),
            style: ButtonStyle::Secondary,
            compact: false,
            enabled: !busy,
        };
        let no_limit = self.tr("sans limite", "no limit");
        View::Column {
            children: vec![
                card(vec![
                    text(self.tr("Nom", "Name"), TextStyle::Strong),
                    row(vec![
                        detail.name.view("name".into(), ""),
                        save("rename", self.tr("Renommer", "Rename")),
                    ]),
                ]),
                card(vec![
                    text(
                        self.tr("Limites et redémarrage", "Limits and restart"),
                        TextStyle::Strong,
                    ),
                    caption(self.tr(
                        "Appliqués tout de suite, sans redémarrer le conteneur.",
                        "Applied at once, without restarting the container.",
                    )),
                    row(vec![
                        field(
                            self.tr("Mémoire au plus (512m, 1.5g)", "Memory limit (512m, 1.5g)"),
                            detail.memory.view("memory".into(), no_limit),
                        ),
                        field(
                            self.tr("Cœurs au plus (0.5, 2)", "CPU limit (0.5, 2)"),
                            detail.cpus.view("cpus".into(), no_limit),
                        ),
                        field(
                            self.tr("Redémarrage", "Restart policy"),
                            View::Select {
                                id: "restart".into(),
                                options: RESTARTS.map(str::to_owned).to_vec(),
                                selected: Some(detail.restart.clone()),
                            },
                        ),
                    ]),
                    row(vec![save("limits", self.tr("Appliquer", "Apply"))]),
                ]),
                card(vec![
                    text(
                        self.tr("Image, variables, ports, volumes", "Image, variables, ports, volumes"),
                        TextStyle::Strong,
                    ),
                    caption(self.tr(
                        "Docker ne peut pas les changer sur un conteneur existant : il faut le recréer. L'ancien est remis en place si le nouveau ne démarre pas.",
                        "Docker cannot change them on an existing container: it has to be recreated. The old one is put back if the new one does not start.",
                    )),
                    row(vec![View::Action {
                        id: "edit".into(),
                        icon: Icon::Restart,
                        label: self.tr("Modifier et recréer…", "Edit and recreate…").into(),
                        style: ButtonStyle::Primary,
                        compact: false,
                        enabled: self.deploy.as_ref().is_none_or(|d| !d.is_running())
                            && !self.waiting.contains_key("form-inspect")
                            && !self.waiting.contains_key("form-image"),
                    }]),
                ]),
            ],
        }
    }
}

fn level_label(english: bool, alerts: bool) -> &'static str {
    match (english, alerts) {
        (true, false) => "All lines",
        (true, true) => "Warnings and errors",
        (false, false) => "Toutes les lignes",
        (false, true) => "Alertes et erreurs",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::containers::tests::{calls, click, container, opened, page, reply, ui};
    use crate::form::tests::inspect;
    use roselet_plugin_sdk::Plugin;
    use roselet_plugin_sdk::api::{Event, Response};

    #[test]
    fn log_lines_are_cleaned_filtered_and_frozen() {
        let mut log = Log::default();
        log.push("\u{1b}[32mINFO\u{1b}[0m ok\r\n\u{1b}[1;31mERROR\u{1b}[0m non\nfin");
        assert_eq!(log.lines, ["INFO ok", "ERROR non"]);
        log.alerts = true;
        assert_eq!(log.matching(), ["ERROR non"]);
        log.alerts = false;
        log.search.set("info");
        assert_eq!(log.matching(), ["INFO ok"]);
        log.search.set("");
        log.frozen = Some((log.lines.clone(), 0));
        log.push(" de ligne\nencore\n");
        assert_eq!(log.matching().len(), 2, "l'affichage ne bouge plus");
        assert_eq!(log.frozen.take().unwrap().1, 2);
        assert_eq!(log.matching().last().unwrap(), "encore");
        log.push(&"x".repeat(100_000));
        log.push("y\n");
        assert_eq!(log.lines.last().unwrap().len(), MAX_TEXT);
        for i in 0..MAX_LOG_LINES {
            log.push(&format!("{i}\n"));
        }
        assert_eq!(log.lines.len(), MAX_LOG_LINES);
    }

    #[test]
    fn processes_are_read_whatever_the_columns() {
        let gnu = processes(&json!({
            "Titles": ["USER", "PID", "%CPU", "%MEM", "VSZ", "COMMAND"],
            "Processes": [["root", "12", "0.5", "1.2", "9", "nginx: master"]],
        }));
        assert_eq!(gnu[0], ["root", "12", "0.5", "1.2", "nginx: master"]);
        let busybox = processes(&json!({
            "Titles": ["PID", "USER", "TIME", "COMMAND"], "Processes": [["1", "app", "0:00", "sh"]],
        }));
        assert_eq!(busybox[0], ["app", "1", "", "", "sh"]);
        assert!(processes(&json!({"Titles": null})).is_empty());
    }

    #[test]
    fn dates_are_short() {
        assert_eq!(
            date(&json!("2026-12-25T14:32:08.12345Z")),
            "2026-12-25 14:32:08 UTC"
        );
        assert_eq!(date(&json!("0001-01-01T00:00:00Z")), "");
        assert_eq!(date(&Value::Null), "");
    }

    /// Fiche de « web » ouverte et lue.
    fn card() -> DockerPlugin {
        let list = json!([container(
            "aaaaaaaaaaaa1111",
            "web",
            "running",
            "Up 1 hour",
            "shop"
        )]);
        let (mut plugin, _) = opened(&list);
        let open = ui(
            &mut plugin,
            UiEvent::Row {
                id: "group:shop".into(),
                row: "aaaaaaaaaaaa1111".into(),
            },
        );
        let asked = calls(&open);
        assert_eq!(asked[0].1, "GET /containers/aaaaaaaaaaaa1111/json");
        // Seul le conteneur de la fiche est relevé.
        assert_eq!(asked.len(), 2);
        assert!(asked[1].1.contains("/stats?stream=false"));
        reply(&mut plugin, &asked[0].0, 200, &inspect().to_string());
        plugin
    }

    fn pane(plugin: &mut DockerPlugin, value: &str) -> Response {
        ui(
            plugin,
            UiEvent::Select {
                id: "pane".into(),
                value: value.into(),
            },
        )
    }

    #[test]
    fn variables_stay_masked_until_asked_and_again_after_leaving() {
        let mut plugin = card();
        let shown = page(&pane(&mut plugin, "env"));
        assert!(shown.contains("TOKEN") && shown.contains(MASK) && !shown.contains("s3cret"));
        assert!(page(&click(&mut plugin, "see:TOKEN")).contains("s3cret"));
        assert!(!page(&click(&mut plugin, "see:TOKEN")).contains("s3cret"));
        assert!(page(&click(&mut plugin, "see-all")).contains("s3cret"));
        pane(&mut plugin, "log");
        assert!(!page(&pane(&mut plugin, "env")).contains("s3cret"));
        for (tab, text) in [
            ("overview", "nginx:1.27"),
            ("mounts", "/srv/site"),
            ("network", "10.1.0.9"),
        ] {
            assert!(page(&pane(&mut plugin, tab)).contains(text), "{tab}");
        }
        let top = calls(&pane(&mut plugin, "processes"));
        assert!(top[0].1.ends_with("/top?ps_args=aux"));
    }

    #[test]
    fn settings_send_only_what_changed() {
        let mut plugin = card();
        pane(&mut plugin, "settings");
        assert!(click(&mut plugin, "limits").requests.is_empty());
        let mut set = |id: &str, value: &str| {
            ui(
                &mut plugin,
                UiEvent::Input {
                    id: id.into(),
                    value: value.into(),
                },
            )
        };
        set("memory", "");
        set("name", "bad/name");
        assert!(page(&click(&mut plugin, "limits")).contains("Modifier et recréer"));
        assert!(click(&mut plugin, "rename").requests.is_empty());
        let mut set = |id: &str, value: &str| {
            ui(
                &mut plugin,
                UiEvent::Input {
                    id: id.into(),
                    value: value.into(),
                },
            )
        };
        set("memory", "1g");
        set("cpus", "0.5");
        set("name", "web2");
        let update = click(&mut plugin, "limits");
        let Some(Request::Docker { path, body, .. }) = update.requests.first() else {
            panic!("{:?}", update.requests);
        };
        assert!(path.ends_with("/update"));
        let body: Value = serde_json::from_str(body.as_ref().unwrap()).unwrap();
        // La limite de processeur garde son écriture d'origine (quota).
        assert_eq!(
            body,
            json!({"Memory": 1 << 30, "MemorySwap": -1, "CpuPeriod": 100_000, "CpuQuota": 50_000})
        );
        let rename = calls(&click(&mut plugin, "rename"));
        assert!(rename[0].1.ends_with("/rename?name=web2"));
    }

    #[test]
    fn a_hidden_log_does_not_redraw_and_killing_needs_two_clicks() {
        let mut plugin = card();
        let id = plugin
            .detail
            .as_ref()
            .unwrap()
            .log
            .following
            .clone()
            .unwrap();
        let data = |plugin: &mut DockerPlugin| {
            plugin.handle(Event::DockerData {
                id: id.clone(),
                data: "ligne\n".into(),
            })
        };
        assert!(data(&mut plugin).view.is_some());
        pane(&mut plugin, "overview");
        assert!(data(&mut plugin).view.is_none());
        assert_eq!(plugin.detail.as_ref().unwrap().log.lines.len(), 2);
        assert!(calls(&click(&mut plugin, "kill")).is_empty());
        let kill = calls(&click(&mut plugin, "kill"));
        assert!(kill[0].1.ends_with("/kill"));
        // Le journal terminé avec le conteneur reprend après l'action.
        plugin.handle(Event::DockerEnd { id, error: None });
        let done = reply(&mut plugin, &kill[0].0, 204, "");
        assert!(
            done.requests
                .iter()
                .any(|r| matches!(r, Request::DockerStream { .. }))
        );
    }
}
