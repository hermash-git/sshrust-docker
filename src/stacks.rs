//! Stacks compose : liste, fichiers `compose` et `.env` modifiables, vérification avec
//! corrections, enregistrement protégé contre l'écrasement, déploiement suivi en direct.
//!
//! Roselet lit et écrit les fichiers (permission `docker.files`) et n'accepte que ceux de la
//! stack. Chaque enregistrement porte l'empreinte du fichier lu : s'il a changé sur le serveur,
//! rien n'est écrit et l'utilisateur choisit.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use roselet_plugin_sdk::api::{
    ButtonStyle, ComposeAction, ComposeDraft, ComposeOption, EditorMark, GridColumn, GridRow, Icon,
    Language, Permission, Request, StackPlace, TabItem, TextStyle, Tone, UiEvent, View,
};
use roselet_plugin_sdk::view::{button, card, muted, row, text};

use serde_json::Value;

use crate::detail::Log;
use crate::history::{self, Clock, Past};
use crate::lint::{self, Fix, Problem};
use crate::{
    Container, DockerPlugin, Project, Tab, action, caption, config_paths, is_safe_name, short,
    status,
};

/// Problèmes et variables affichés au plus.
const MAX_SHOWN: usize = 20;
/// Taille d'un fichier dans l'éditeur (la même que Roselet).
const MAX_FILE: usize = 60 * 1024;
/// Au-delà (tous les fichiers de la stack), pas de vérification pendant la frappe : le calcul
/// d'un plugin est compté par Roselet, qui l'arrêterait. Docker vérifie toujours.
const MAX_LIVE: usize = 24 * 1024;
/// Lignes différentes montrées au plus en cas de conflit.
const MAX_DIFF: usize = 60;
/// Commandes finies dont la sortie est gardée en mémoire (une par stack).
const MAX_RUNS: usize = 12;
/// Lancements passés montrés pour une stack.
const MAX_PAST_SHOWN: usize = 100;
/// Paires de lignes comparées au plus pour les trouver (calcul compté par Roselet).
const MAX_COMPARED: usize = 250_000;

/// Réponse de Roselet : le dossier du fichier n'existe pas ici.
const MISSING: &str = "no such folder on this server";

const OPTIONS: [(ComposeOption, &str); 4] = [
    (ComposeOption::PullAlways, "--pull always"),
    (ComposeOption::Build, "--build"),
    (ComposeOption::ForceRecreate, "--force-recreate"),
    (ComposeOption::RemoveOrphans, "--remove-orphans"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileState {
    Loading,
    Ready,
    /// N'existe pas encore sur le serveur (`.env`).
    Absent,
    Failed(String),
    /// Changé sur le serveur : rien n'a été écrit, l'utilisateur choisit.
    Conflict,
}

/// Fichier de la stack ouvert.
#[derive(Debug)]
struct File {
    path: String,
    /// Le chemin est celui d'un conteneur : le vrai fichier.
    place: Option<StackPlace>,
    env: bool,
    /// Numéro unique : l'éditeur gardé par Roselet n'est jamais celui d'un autre fichier.
    number: u64,
    state: FileState,
    text: String,
    /// Texte du serveur (`None` : le fichier n'existe pas).
    original: Option<String>,
    version: Option<String>,
    /// Fins de ligne Windows partout : retirées pour l'édition, remises à l'enregistrement.
    crlf: bool,
    revision: u32,
    line: Option<u32>,
    /// Lecture ou écriture en cours.
    waiting: Option<String>,
    /// Texte en cours d'écriture.
    saving: Option<String>,
    /// En conflit : ce que le serveur contient maintenant.
    theirs: Option<(Option<String>, Option<String>)>,
    /// `.env` : valeurs affichées à la demande.
    shown: bool,
}

impl File {
    fn new(path: String, number: u64) -> Self {
        Self {
            env: path.ends_with("/.env"),
            path,
            place: None,
            number,
            state: FileState::Loading,
            text: String::new(),
            original: None,
            version: None,
            crlf: false,
            revision: 0,
            line: None,
            waiting: None,
            saving: None,
            theirs: None,
            shown: false,
        }
    }

    fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    fn dirty(&self) -> bool {
        matches!(self.state, FileState::Ready | FileState::Conflict)
            && self.original.as_ref() != Some(&self.text)
    }

    /// Nouveau texte mis par le plugin (lecture, correction), curseur sur `line`.
    fn set(&mut self, text: String, line: Option<usize>) {
        self.text = text;
        self.revision += 1;
        self.line = line.and_then(|l| u32::try_from(l).ok());
    }

    /// Texte et empreinte du serveur.
    fn load(&mut self, content: Option<String>, version: Option<String>) {
        let same = self.original.is_some() && self.version == version;
        self.version = version;
        let Some(content) = content else {
            self.state = FileState::Absent;
            self.original = None;
            self.text.clear();
            return;
        };
        self.state = FileState::Ready;
        if same {
            return;
        }
        let all = content.matches('\n').count();
        self.crlf = all > 0 && content.matches("\r\n").count() == all;
        let content = if self.crlf {
            content.replace("\r\n", "\n")
        } else {
            content
        };
        self.original = Some(content.clone());
        self.set(content, None);
    }

    /// Texte à écrire, avec les fins de ligne d'origine.
    fn written(&self) -> String {
        if self.crlf {
            self.text.replace("\r\n", "\n").replace('\n', "\r\n")
        } else {
            self.text.clone()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pane {
    File(usize),
    Services,
    Output,
}

/// Étapes d'un enregistrement ou d'un déploiement, dans l'ordre ; la première qui échoue
/// arrête les suivantes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Save(usize),
    Check,
    Up,
}

/// Commande compose lancée : sortie suivie en direct.
#[derive(Debug)]
struct Run {
    id: String,
    project: String,
    action: ComposeAction,
    command: String,
    log: Log,
    end: End,
    /// Fin, à l'heure du serveur (demandée après coup).
    time: Option<i64>,
}

#[derive(Debug, PartialEq, Eq)]
enum End {
    Running,
    Done,
    /// Code de sortie, ou erreur de connexion.
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leave {
    Close,
    Host(u64),
}

/// Avis de `docker compose config` sur le serveur.
#[derive(Debug, Default)]
enum Verdict {
    #[default]
    None,
    Running(String),
    /// Problèmes et fichier dont ils parlent ; vide = accepté.
    Done(Vec<Problem>, Option<usize>),
}

/// Stack ouverte.
#[derive(Debug)]
pub(crate) struct Stack {
    project: Project,
    /// Autres fichiers notés par Docker sur des conteneurs plus anciens, à essayer si les
    /// derniers sont introuvables.
    older: Vec<Vec<String>>,
    /// Fichiers cherchés sans succès.
    lost: Vec<String>,
    files: Vec<File>,
    pane: Pane,
    services: Option<Vec<Container>>,
    options: Vec<ComposeOption>,
    /// Problèmes trouvés par le plugin, par fichier (même ordre que `files`).
    problems: Vec<Vec<Problem>>,
    verdict: Verdict,
    /// Change avec les problèmes : un clic sur une page plus ancienne est ignoré.
    generation: u64,
    steps: VecDeque<Step>,
    run: Option<Run>,
    confirm_down: bool,
    leave: Option<Leave>,
    /// Déploiement en attente : variables que Docker remplacerait par du vide.
    blank: Vec<String>,
}

impl Stack {
    fn dirty(&self) -> bool {
        self.files.iter().any(File::dirty)
    }

    /// Conteneur de l'outil qui a créé la stack et range ses fichiers.
    fn owner(&self) -> Option<&str> {
        let place = self.files.iter().find_map(|f| f.place.as_ref())?;
        Some(&place.container)
    }

    /// Une écriture, une vérification ou une commande est en cours.
    fn busy(&self) -> bool {
        !self.steps.is_empty()
            || self.files.iter().any(|f| f.saving.is_some())
            || matches!(self.verdict, Verdict::Running(_))
            || self.run.as_ref().is_some_and(|r| r.end == End::Running)
    }

    /// Trop long pour être vérifié à chaque frappe.
    fn long(&self) -> bool {
        self.files.iter().map(|f| f.text.len()).sum::<usize>() > MAX_LIVE
    }

    /// Noms du `.env`, s'il a été lu (absent = aucun).
    fn env_names(&self) -> Option<Vec<String>> {
        let env = self.files.iter().find(|f| f.env)?;
        match env.state {
            FileState::Ready | FileState::Conflict | FileState::Absent => {
                Some(lint::env_names(&env.text))
            }
            _ => None,
        }
    }

    /// Fichiers compose modifiés.
    fn dirty_compose(&self) -> Vec<usize> {
        let dirty = |i: &usize| !self.files[*i].env && self.files[*i].dirty();
        (0..self.files.len()).filter(dirty).collect()
    }

    fn recheck(&mut self, english: bool) {
        self.generation += 1;
        if self.long() {
            self.problems = vec![Vec::new(); self.files.len()];
            return;
        }
        let names = self.env_names();
        let whole = self.files.iter().filter(|f| !f.env).count() == 1;
        self.problems = self
            .files
            .iter()
            .map(|file| match (&file.state, file.env) {
                (FileState::Ready | FileState::Conflict, true) => lint::env(&file.text, english),
                (FileState::Ready | FileState::Conflict, false) => {
                    lint::compose(&file.text, whole, names.as_deref(), english)
                }
                _ => Vec::new(),
            })
            .collect();
    }

    /// Tout ce qui est signalé pour un fichier : l'avis du serveur d'abord.
    fn all_problems(&self, file: usize) -> Vec<Problem> {
        let mut all = match &self.verdict {
            Verdict::Done(problems, about)
                if !self.files[file].env && about.is_none_or(|a| a == file) =>
            {
                problems.clone()
            }
            _ => Vec::new(),
        };
        all.extend(self.problems.get(file).cloned().unwrap_or_default());
        all
    }
}

#[derive(Debug, Default)]
pub(crate) struct Stacks {
    pub(crate) open: Option<Stack>,
    /// Dernière commande des stacks refermées, peut-être encore en cours.
    runs: Vec<Run>,
    pub(crate) clock: Option<Clock>,
    /// Commandes lancées depuis Roselet sur cet hôte, la plus récente d'abord.
    past: Vec<Past>,
    past_asked: bool,
    /// Réponse arrivée : la liste peut être complétée sans rien écraser.
    past_read: bool,
}

impl Stacks {
    pub(crate) fn open_name(&self) -> Option<&str> {
        self.open.as_ref().map(|s| s.project.name.as_str())
    }

    /// Une commande de cette stack n'est pas encore notée avec sa date.
    fn undated(&self, project: &str) -> bool {
        let open = self.open.as_ref().and_then(|s| s.run.as_ref());
        open.into_iter()
            .chain(&self.runs)
            .any(|r| r.project == project && r.time.is_none())
    }

    fn run(&mut self, id: &str) -> Option<&mut Run> {
        let open = self.open.as_mut().and_then(|s| s.run.as_mut());
        open.into_iter()
            .chain(self.runs.iter_mut())
            .find(|r| r.id == id)
    }
}

impl DockerPlugin {
    pub(crate) fn stack_dirty(&self) -> bool {
        self.stacks.open.as_ref().is_some_and(Stack::dirty)
    }

    /// Liste relue : une stack arrêtée par `down` quitte `compose ls`, elle reste ici pour
    /// pouvoir être relancée.
    pub(crate) fn projects_read(&mut self, listed: Vec<Project>) {
        let old = std::mem::replace(&mut self.projects, listed);
        for mut project in old {
            if !self.projects.iter().any(|p| p.name == project.name) {
                project.status.clear();
                self.projects.push(project);
            }
        }
        self.projects.sort_by(|a, b| a.name.cmp(&b.name));
        if let Some(stack) = &mut self.stacks.open
            && let Some(found) = self.projects.iter().find(|p| p.name == stack.project.name)
        {
            stack.project.status.clone_from(&found.status);
        }
    }

    /// Fichiers du dernier déploiement d'abord. Quand un outil change l'emplacement d'une stack,
    /// les conteneurs qu'il n'a pas recréés gardent l'ancien : `compose ls` donne alors les deux
    /// à la suite, comme si la stack avait deux fichiers.
    pub(crate) fn file_sets(&self, project: &Project) -> Vec<Vec<String>> {
        let mut mine: Vec<&Container> = self
            .containers
            .iter()
            .filter(|c| c.project == project.name && !c.config_files.is_empty())
            .collect();
        mine.sort_by_key(|c| std::cmp::Reverse(c.created));
        let mut sets: Vec<Vec<String>> = Vec::new();
        for container in mine {
            let set = config_paths(&container.config_files);
            // Roselet n'ouvre que les fichiers donnés par `compose ls`.
            let known = set.iter().all(|f| project.files.contains(f));
            if !set.is_empty() && known && !sets.contains(&set) {
                sets.push(set);
            }
        }
        if sets.is_empty() {
            sets.push(project.files.clone());
        }
        sets
    }

    /// Fichiers à ouvrir pour ce projet : les compose, puis le `.env` de leur dossier.
    fn stack_files(&mut self, project: &Project) -> Vec<File> {
        let mut files = Vec::new();
        if self.can(Permission::DockerFiles) {
            // Roselet n'ouvre que ces noms.
            let yaml = |f: &&String| f.ends_with(".yml") || f.ends_with(".yaml");
            let mut paths: Vec<String> = project.files.iter().filter(yaml).cloned().collect();
            if let Some(first) = project.files.first()
                && let Some((folder, _)) = first.rsplit_once('/')
            {
                paths.push(format!("{folder}/.env"));
            }
            for path in paths {
                self.seq += 1;
                files.push(File::new(path, self.seq));
            }
        }
        files
    }

    pub(crate) fn open_stack(&mut self, name: &str) -> Vec<Request> {
        let Some(mut project) = self.projects.iter().find(|p| p.name == name).cloned() else {
            return Vec::new();
        };
        let mut older = self.file_sets(&project);
        project.files = older.remove(0);
        let files = self.stack_files(&project);
        let count = files.len();
        self.put_away();
        let runs = &mut self.stacks.runs;
        let run = runs.iter().position(|r| r.project == project.name);
        let run = run.map(|i| runs.remove(i));
        self.stacks.open = Some(Stack {
            pane: if count > 0 {
                Pane::File(0)
            } else {
                Pane::Services
            },
            project,
            older,
            lost: Vec::new(),
            files,
            services: None,
            options: Vec::new(),
            problems: vec![Vec::new(); count],
            verdict: Verdict::None,
            generation: 0,
            steps: VecDeque::new(),
            run,
            confirm_down: false,
            leave: None,
            blank: Vec::new(),
        });
        self.error = None;
        self.notice = None;
        let mut requests = self.refresh_stack();
        requests.extend(self.ask_past());
        requests
    }

    /// Déploiements déjà retenus pour cet hôte, demandés une fois.
    pub(crate) fn ask_past(&mut self) -> Option<Request> {
        let host = self.host.filter(|_| self.can(Permission::Storage))?;
        if std::mem::replace(&mut self.stacks.past_asked, true) {
            return None;
        }
        Some(Request::StorageGet {
            key: format!("runs:{host}"),
        })
    }

    /// Retient les déploiements faits par un autre outil : Docker n'en garde pas la liste, mais
    /// leurs conteneurs sont neufs. Regarde `found`, sinon la liste des conteneurs.
    pub(crate) fn note_deployments(&mut self, found: Option<&[Container]>) -> Option<Request> {
        let host = self.host.filter(|_| self.stacks.past_read)?;
        let mut newest: BTreeMap<&str, i64> = BTreeMap::new();
        for container in found.unwrap_or(&self.containers) {
            if !container.project.is_empty() && container.created > 0 {
                let last = newest.entry(&container.project).or_default();
                *last = container.created.max(*last);
            }
        }
        let mut changed = false;
        for (project, time) in newest {
            // Lancé d'ici : sera noté à sa fin, avec son résultat.
            if !self.stacks.undated(project) {
                changed |= history::see(&mut self.stacks.past, project, time);
            }
        }
        changed.then(|| Request::StorageSet {
            key: format!("runs:{host}"),
            value: Some(history::save(&self.stacks.past)),
        })
    }

    /// Referme la stack ; la sortie de sa dernière commande est gardée.
    fn put_away(&mut self) {
        if let Some(run) = self.stacks.open.take().and_then(|s| s.run) {
            self.stacks.runs.insert(0, run);
            self.stacks.runs.truncate(MAX_RUNS);
        }
    }

    pub(crate) fn history_read(&mut self, key: &str, value: Option<&str>) {
        if self.host.is_some_and(|h| key == format!("runs:{h}")) {
            // Une commande finie pendant la lecture est plus récente que tout le reste.
            self.stacks.past.extend(history::load(value.unwrap_or("")));
            self.stacks.past_read = true;
        }
    }

    /// Heure du serveur : date les commandes qui viennent de finir et les retient.
    pub(crate) fn clock_read(&mut self, json: &Value) -> Option<Request> {
        let clock = json["SystemTime"].as_str().and_then(Clock::parse)?;
        let stacks = &mut self.stacks;
        stacks.clock = Some(clock);
        let open = stacks.open.as_mut().and_then(|s| s.run.as_mut());
        let mut new = false;
        for run in open.into_iter().chain(stacks.runs.iter_mut()) {
            if run.end == End::Running || run.time.is_some() {
                continue;
            }
            run.time = Some(clock.now);
            let past = Past {
                project: run.project.clone(),
                action: run.action,
                ok: run.end == End::Done,
                time: clock.now,
                seen: false,
            };
            history::add(&mut stacks.past, past);
            new = true;
        }
        let host = self.host.filter(|_| new)?;
        self.can(Permission::Storage).then(|| Request::StorageSet {
            key: format!("runs:{host}"),
            value: Some(history::save(&self.stacks.past)),
        })
    }

    /// Relit les services et les fichiers sans modification en cours.
    pub(crate) fn refresh_stack(&mut self) -> Vec<Request> {
        let Some(stack) = &self.stacks.open else {
            return Vec::new();
        };
        let idle: Vec<usize> = (0..stack.files.len())
            .filter(|i| {
                let file = &stack.files[*i];
                file.waiting.is_none() && !file.dirty() && file.state != FileState::Conflict
            })
            .collect();
        let mut requests: Vec<Request> =
            idle.into_iter().filter_map(|i| self.read_file(i)).collect();
        requests.extend(self.read_services());
        requests.extend(self.call("info", "GET", "/info".into()));
        requests
    }

    fn read_services(&mut self) -> Option<Request> {
        let name = self.stacks.open.as_ref()?.project.name.clone();
        // {"label":["com.docker.compose.project=NOM"]} ; le nom a été vérifié.
        let path = format!(
            "/containers/json?all=1&filters=%7B%22label%22%3A%5B%22com.docker.compose.project%3D{name}%22%5D%7D"
        );
        self.call("stack-services", "GET", path)
    }

    pub(crate) fn services_read(&mut self, found: Vec<Container>) {
        if let Some(stack) = &mut self.stacks.open {
            stack.services = Some(found);
        }
    }

    fn read_file(&mut self, index: usize) -> Option<Request> {
        let host = self.host?;
        let id = self.next_id("stack-read");
        let stack = self.stacks.open.as_mut()?;
        let file = stack.files.get_mut(index)?;
        file.waiting = Some(id.clone());
        Some(Request::StackRead {
            id,
            host,
            project: stack.project.name.clone(),
            file: file.path.clone(),
        })
    }

    /// Lance l'étape suivante ; aucune = terminé.
    fn advance(&mut self) -> Vec<Request> {
        let Some(stack) = &mut self.stacks.open else {
            return Vec::new();
        };
        let Some(step) = stack.steps.pop_front() else {
            return Vec::new();
        };
        let request = match step {
            Step::Save(index) => self.write_file(index),
            Step::Check => self.check_stack(),
            Step::Up => self.start(ComposeAction::Up),
        };
        request.into_iter().collect()
    }

    fn write_file(&mut self, index: usize) -> Option<Request> {
        let host = self.host?;
        let id = self.next_id("stack-write");
        let stack = self.stacks.open.as_mut()?;
        let file = stack.files.get_mut(index)?;
        file.waiting = Some(id.clone());
        file.saving = Some(file.text.clone());
        Some(Request::StackWrite {
            id,
            host,
            project: stack.project.name.clone(),
            file: file.path.clone(),
            content: file.written(),
            version: file.version.clone(),
        })
    }

    /// `docker compose config` sur le serveur, avec le texte de l'éditeur si un seul fichier
    /// est modifié (compose n'en lit qu'un sur son entrée).
    fn check_stack(&mut self) -> Option<Request> {
        let host = self.host?;
        let id = self.next_id("stack-check");
        let stack = self.stacks.open.as_mut()?;
        let draft = match stack.dirty_compose().as_slice() {
            [one] => Some(ComposeDraft {
                file: stack.files[*one].path.clone(),
                content: stack.files[*one].text.clone(),
            }),
            _ => None,
        };
        stack.verdict = Verdict::Running(id.clone());
        Some(Request::DockerCompose {
            id,
            host,
            action: ComposeAction::Config,
            project: Some(stack.project.name.clone()),
            files: stack.project.files.clone(),
            options: Vec::new(),
            live: false,
            draft,
        })
    }

    /// Lance une commande suivie en direct et montre sa sortie.
    fn start(&mut self, action: ComposeAction) -> Option<Request> {
        let host = self.host?;
        let id = self.next_id("stack-run");
        let stack = self.stacks.open.as_mut()?;
        let options = if action == ComposeAction::Up {
            stack.options.clone()
        } else {
            Vec::new()
        };
        // Comme Roselet la lance : aux vrais emplacements, et sans les fichiers introuvables
        // quand Docker peut s'en passer.
        let by_name = matches!(action, ComposeAction::Down | ComposeAction::Restart);
        let lost = stack
            .files
            .iter()
            .any(|f| !f.env && matches!(f.state, FileState::Failed(_)));
        let mut command = format!("docker compose -p {}", stack.project.name);
        for path in stack.project.files.iter().filter(|_| !(by_name && lost)) {
            let known = stack.files.iter().find(|f| f.path == *path);
            let place = known.and_then(|f| f.place.as_ref());
            command.push_str(&format!(" -f {}", place.map_or(path, |p| &p.path)));
        }
        command.push_str(match action {
            ComposeAction::Up => " up -d",
            ComposeAction::Down => " down",
            ComposeAction::Restart => " restart",
            _ => " pull",
        });
        for (option, word) in OPTIONS {
            if options.contains(&option) {
                command.push_str(&format!(" {word}"));
            }
        }
        stack.run = Some(Run {
            id: id.clone(),
            project: stack.project.name.clone(),
            action,
            command,
            log: Log::default(),
            end: End::Running,
            time: None,
        });
        stack.pane = Pane::Output;
        stack.confirm_down = false;
        Some(Request::DockerCompose {
            id,
            host,
            action,
            project: Some(stack.project.name.clone()),
            files: stack.project.files.clone(),
            options,
            live: true,
            draft: None,
        })
    }

    fn save_all(&mut self, only: Option<usize>) -> Vec<Request> {
        let Some(stack) = &mut self.stacks.open else {
            return Vec::new();
        };
        if stack.busy() {
            return Vec::new();
        }
        stack.steps = (0..stack.files.len())
            .filter(|i| only.is_none_or(|o| o == *i))
            .filter(|i| stack.files[*i].dirty() && stack.files[*i].state == FileState::Ready)
            .map(Step::Save)
            .collect();
        self.error = None;
        self.advance()
    }

    /// Enregistre ce qui a changé, vérifie, puis déploie. Un seul fichier compose modifié est
    /// vérifié AVANT d'être écrit ; le `.env` est écrit d'abord, car la vérification le lit.
    fn deploy_stack(&mut self) -> Vec<Request> {
        let files = self.can(Permission::DockerFiles);
        let Some(stack) = &mut self.stacks.open else {
            return Vec::new();
        };
        if stack.busy() || stack.files.iter().any(|f| f.state == FileState::Conflict) {
            return Vec::new();
        }
        let compose = stack.dirty_compose();
        let env = (0..stack.files.len()).filter(|i| stack.files[*i].env && stack.files[*i].dirty());
        let mut steps: VecDeque<Step> = env.map(Step::Save).collect();
        if compose.len() == 1 {
            steps.push_back(Step::Check);
        }
        steps.extend(compose.iter().map(|i| Step::Save(*i)));
        if files && compose.len() != 1 {
            steps.push_back(Step::Check);
        }
        steps.push_back(Step::Up);
        stack.steps = steps;
        self.error = None;
        self.notice = None;
        self.advance()
    }

    fn file_error(&self, error: &str) -> String {
        let known = [
            (
                "permission denied or missing folder",
                "Fichier refusé : ni l’utilisateur SSH ni sudo ne peuvent l’ouvrir.",
                "File refused: neither the SSH user nor sudo can open it.",
            ),
            (
                "sudo asks for a password",
                "Fichier réservé à root : Roselet a besoin du mot de passe sudo pour l’ouvrir. Cliquez sur Actualiser pour le donner.",
                "File reserved to root: Roselet needs the sudo password to open it. Click Refresh to give it.",
            ),
            (
                MISSING,
                "Ce fichier n’est pas sur ce serveur, ni dans les dossiers montés par ses conteneurs. L’outil qui a créé la stack (Dockhand…) tourne sans doute sur une autre machine, ou a déplacé le fichier depuis : modifiez-la et déployez-la depuis cet outil. « Redémarrer » et « Arrêter » marchent ici.",
                "This file is not on this server, nor in the folders mounted by its containers. The tool that made the stack (Dockhand…) probably runs on another machine, or has moved the file since: change and deploy it from that tool. \u{201c}Restart\u{201d} and \u{201c}Stop\u{201d} work here.",
            ),
            (
                "several containers have a file at this path",
                "Plusieurs conteneurs ont un fichier à cet endroit : Roselet ne peut pas savoir lequel est le bon.",
                "Several containers have a file at this path: Roselet cannot tell which one is right.",
            ),
            (
                "not a regular file",
                "Ce n’est pas un fichier ordinaire.",
                "This is not a regular file.",
            ),
            (
                "too large",
                "Fichier trop grand pour l’éditeur (60 Ko au plus).",
                "File too large for the editor (60 KB at most).",
            ),
            (
                "not a UTF-8 text",
                "Ce fichier n’est pas un texte UTF-8.",
                "This file is not a UTF-8 text.",
            ),
            (
                "not one of the files of this stack",
                "Docker ne donne plus ce fichier pour cette stack (arrêtée depuis ?). Déployez-la pour le rouvrir.",
                "Docker no longer gives this file for this stack (stopped since?). Deploy it to open the file again.",
            ),
            (
                "the server could not write it",
                "Le serveur n’a pas pu écrire le fichier (disque plein ?) : rien n’a été changé.",
                "The server could not write the file (disk full?): nothing was changed.",
            ),
        ];
        for (mark, fr, en) in known {
            if error.contains(mark) {
                return self.tr(fr, en).to_owned();
            }
        }
        if let Some((_, backup)) = error.split_once("the previous text is kept in ") {
            return format!(
                "{} {backup}",
                self.tr(
                    "L’écriture s’est arrêtée en route. L’ancien texte est gardé sur le serveur dans",
                    "The write stopped half way. The previous text is kept on the server in",
                )
            );
        }
        error.to_owned()
    }

    /// Réponse à une lecture ; `false` = pas pour une stack.
    pub(crate) fn stack_file(
        &mut self,
        id: &str,
        content: Option<String>,
        version: Option<String>,
        place: Option<StackPlace>,
    ) -> bool {
        let english = self.english;
        let Some(stack) = &mut self.stacks.open else {
            return false;
        };
        let Some(file) = stack
            .files
            .iter_mut()
            .find(|f| f.waiting.as_deref() == Some(id))
        else {
            return false;
        };
        file.waiting = None;
        file.place = place;
        if file.state == FileState::Conflict {
            file.theirs = Some((content, version));
        } else if !file.dirty() {
            // Modifié pendant la lecture : la frappe reste, l'enregistrement dira le conflit.
            file.load(content, version);
        }
        stack.recheck(english);
        true
    }

    pub(crate) fn stack_saved(&mut self, id: &str, version: String) -> Vec<Request> {
        let Some(stack) = &mut self.stacks.open else {
            return Vec::new();
        };
        let Some(file) = stack
            .files
            .iter_mut()
            .find(|f| f.waiting.as_deref() == Some(id))
        else {
            return Vec::new();
        };
        file.waiting = None;
        file.original = file.saving.take();
        file.version = Some(version);
        let name = file.name().to_owned();
        self.notice = Some(if self.english {
            format!("{name} saved.")
        } else {
            format!("{name} enregistré.")
        });
        self.advance()
    }

    /// Le fichier a changé sur le serveur : on relit sa version, l'utilisateur choisit.
    pub(crate) fn stack_conflict(&mut self, id: &str) -> Vec<Request> {
        let Some(stack) = &mut self.stacks.open else {
            return Vec::new();
        };
        let Some(index) = stack
            .files
            .iter()
            .position(|f| f.waiting.as_deref() == Some(id))
        else {
            return Vec::new();
        };
        stack.steps.clear();
        stack.pane = Pane::File(index);
        let file = &mut stack.files[index];
        file.saving = None;
        file.theirs = None;
        file.shown = true;
        file.state = FileState::Conflict;
        self.notice = None;
        self.read_file(index).into_iter().collect()
    }

    /// Les fichiers du dernier déploiement ne sont pas sur ce serveur : ceux d'avant, s'il y en a.
    fn try_older(&mut self) -> Option<Vec<Request>> {
        let stack = self.stacks.open.as_mut()?;
        if stack.older.is_empty() || stack.dirty() || stack.busy() {
            return None;
        }
        let set = stack.older.remove(0);
        let lost = std::mem::replace(&mut stack.project.files, set);
        stack.lost.extend(lost);
        let project = stack.project.clone();
        let files = self.stack_files(&project);
        let stack = self.stacks.open.as_mut()?;
        stack.problems = vec![Vec::new(); files.len()];
        stack.files = files;
        if matches!(stack.pane, Pane::File(_)) {
            stack.pane = Pane::File(0);
        }
        let count = stack.files.len();
        Some((0..count).filter_map(|i| self.read_file(i)).collect())
    }

    /// Demande de la stack finie sur une erreur ; `None` = pas pour elle.
    pub(crate) fn stack_ended(&mut self, id: &str, error: &str) -> Option<Vec<Request>> {
        let reason = self.file_error(error);
        if let Some(run) = self.stacks.run(id) {
            run.end = End::Failed(reason);
            return Some(Vec::new());
        }
        let stack = self.stacks.open.as_mut()?;
        if matches!(&stack.verdict, Verdict::Running(running) if running == id) {
            stack.verdict = Verdict::None;
            stack.steps.clear();
            self.error = Some(reason);
            return Some(Vec::new());
        }
        let file = stack
            .files
            .iter_mut()
            .find(|f| f.waiting.as_deref() == Some(id))?;
        file.waiting = None;
        stack.steps.clear();
        if file.saving.take().is_some() || file.dirty() {
            self.error = Some(format!("{} : {reason}", file.name()));
        } else {
            let missing = !file.env && error.contains(MISSING);
            file.state = FileState::Failed(reason);
            if missing && let Some(requests) = self.try_older() {
                return Some(requests);
            }
        }
        Some(Vec::new())
    }

    /// Sortie d'une commande suivie ; `None` = pas pour une stack, sinon « à redessiner ».
    pub(crate) fn stack_data(&mut self, id: &str, data: &str) -> Option<bool> {
        self.stacks.run(id)?.log.push(data);
        let shown =
            |s: &Stack| s.pane == Pane::Output && s.run.as_ref().is_some_and(|r| r.id == id);
        Some(self.tab == Tab::Compose && self.stacks.open.as_ref().is_some_and(shown))
    }

    /// Fin d'une commande de la stack ; `None` = pas pour elle.
    pub(crate) fn stack_output(
        &mut self,
        id: &str,
        code: Option<u32>,
        stdout: &str,
        stderr: &str,
    ) -> Option<Vec<Request>> {
        let english = self.english;
        if let Some(run) = self.stacks.run(id) {
            run.log.end(None);
            if code == Some(0) {
                run.end = End::Done;
                self.notice = Some(self.tr("Fait.", "Done.").into());
            } else {
                let code = code.map_or_else(|| "?".to_owned(), |c| c.to_string());
                run.end = End::Failed(format!("code {code}"));
            }
            // Même après un échec, une partie des conteneurs a pu changer.
            let mut requests = self.refresh();
            // Stack refermée ou autre onglet : l'heure de fin est demandée quand même.
            if self.stacks.open.is_none() || self.tab != Tab::Compose {
                requests.extend(self.call("info", "GET", "/info".into()));
            }
            return Some(requests);
        }
        let stack = self.stacks.open.as_mut()?;
        if !matches!(&stack.verdict, Verdict::Running(running) if running == id) {
            return None;
        }
        let compose: Vec<usize> = (0..stack.files.len())
            .filter(|i| !stack.files[*i].env)
            .collect();
        // Fichier dont parle un numéro de ligne : le brouillon, ou le seul fichier.
        let about = match (stack.dirty_compose().as_slice(), compose.as_slice()) {
            ([one], _) | ([], [one]) => Some(*one),
            _ => None,
        };
        let ok = code == Some(0);
        let output = if stderr.trim().is_empty() {
            stdout
        } else {
            stderr
        };
        let problems = verdict(output, ok, about.is_some(), english);
        stack.generation += 1;
        stack.verdict = Verdict::Done(problems, about);
        if ok {
            // Un outil comme Dockhand garde des variables hors du `.env` : déployer sans elles
            // viderait un mot de passe. Demandé d'abord.
            if !stack.steps.is_empty() && stack.owner().is_some() {
                stack.blank = blank_variables(output);
                if !stack.blank.is_empty() {
                    return Some(Vec::new());
                }
            }
            if stack.steps.is_empty() {
                self.notice = Some(self.tr("Fichier valide.", "Valid file.").into());
            }
            return Some(self.advance());
        }
        if !stack.steps.is_empty() {
            stack.steps.clear();
            self.error = Some(
                self.tr(
                    "Docker refuse le fichier compose : rien n’a été déployé.",
                    "Docker refuses the compose file: nothing was deployed.",
                )
                .into(),
            );
        }
        if let Some(stack) = &mut self.stacks.open
            && !matches!(stack.pane, Pane::File(i) if !stack.files[i].env)
        {
            stack.pane = Pane::File(about.unwrap_or(0));
        }
        Some(Vec::new())
    }

    fn close_stack(&mut self) -> Vec<Request> {
        self.put_away();
        self.error = None;
        self.notice = None;
        self.refresh()
    }

    /// Geste dans l'onglet Stacks ; `None` = pas pour lui.
    pub(crate) fn stack_ui(&mut self, event: &UiEvent) -> Option<Vec<Request>> {
        let english = self.english;
        match event {
            UiEvent::Select { id, value } if id == "host" => {
                // Changer d'hôte ferait perdre des modifications : demandé d'abord.
                if !self.stack_dirty() {
                    return None;
                }
                let host = self
                    .hosts
                    .iter()
                    .copied()
                    .find(|h| self.host_name(*h) == *value)?;
                if self.host != Some(host)
                    && let Some(stack) = &mut self.stacks.open
                {
                    stack.leave = Some(Leave::Host(host));
                }
                Some(Vec::new())
            }
            _ if self.tab != Tab::Compose => None,
            UiEvent::Row { id, row } if id == "stacks" => Some(self.open_stack(row)),
            UiEvent::Row { id, .. } if id == "services" => {
                let UiEvent::Row { row, .. } = event else {
                    return None;
                };
                Some(self.open_service(row))
            }
            UiEvent::Select { id, value } if id == "stack-tab" => {
                let stack = self.stacks.open.as_mut()?;
                stack.pane = match value.as_str() {
                    "services" => Pane::Services,
                    "output" => Pane::Output,
                    file => Pane::File(
                        file.strip_prefix("file:")?
                            .parse()
                            .ok()
                            .filter(|i| *i < stack.files.len())?,
                    ),
                };
                Some(Vec::new())
            }
            UiEvent::Input { id, value } => {
                let number: u64 = id.strip_prefix("edit:")?.parse().ok()?;
                let stack = self.stacks.open.as_mut()?;
                let file = stack.files.iter_mut().find(|f| f.number == number)?;
                file.text.clone_from(value);
                // L'avis du serveur portait sur l'ancien texte.
                if matches!(stack.verdict, Verdict::Done(..)) {
                    stack.verdict = Verdict::None;
                }
                stack.recheck(english);
                // La vérification portait sur l'ancien texte : le déploiement est abandonné.
                if !std::mem::take(&mut stack.blank).is_empty() {
                    stack.steps.clear();
                }
                Some(Vec::new())
            }
            UiEvent::Submit { id } => {
                let number: u64 = id.strip_prefix("edit:")?.parse().ok()?;
                let stack = self.stacks.open.as_ref()?;
                let index = stack.files.iter().position(|f| f.number == number)?;
                Some(self.save_all(Some(index)))
            }
            UiEvent::Toggle { id, value } => {
                let word = id.strip_prefix("option:")?;
                let (option, _) = OPTIONS.into_iter().find(|(_, w)| *w == word)?;
                let stack = self.stacks.open.as_mut()?;
                stack.options.retain(|o| *o != option);
                if *value {
                    stack.options.push(option);
                }
                Some(Vec::new())
            }
            UiEvent::Click { id } => self.stack_click(id),
            _ => None,
        }
    }

    fn stack_click(&mut self, id: &str) -> Option<Vec<Request>> {
        if let Some((word, name)) = id.split_once(':')
            && let "stack-up" | "stack-restart" = word
        {
            let mut requests = self.open_stack(name);
            self.stacks.open.as_ref()?;
            requests.extend(self.start(if word == "stack-up" {
                ComposeAction::Up
            } else {
                ComposeAction::Restart
            }));
            return Some(requests);
        }
        let stack = self.stacks.open.as_mut()?;
        if id != "stack-leave-yes" {
            stack.leave = None;
        }
        if let Some(rest) = id.strip_prefix("problem-") {
            let mut parts = rest.split(':');
            let (word, generation, index) = (parts.next()?, parts.next()?, parts.next()?);
            if generation.parse() != Ok(stack.generation) {
                return Some(Vec::new());
            }
            let Pane::File(file) = stack.pane else {
                return Some(Vec::new());
            };
            let index: usize = index.parse().ok()?;
            let problem = stack.all_problems(file).into_iter().nth(index)?;
            if word == "fix" {
                self.fix(file, problem.fix?.0);
            } else {
                let file = &mut stack.files[file];
                file.set(file.text.clone(), Some(problem.line));
            }
            return Some(Vec::new());
        }
        let current = match stack.pane {
            Pane::File(i) => Some(i),
            _ => None,
        };
        Some(match id {
            "stack-close" => {
                if stack.dirty() {
                    stack.leave = Some(Leave::Close);
                    return Some(Vec::new());
                }
                self.close_stack()
            }
            "stack-leave-no" => {
                stack.leave = None;
                Vec::new()
            }
            "stack-leave-yes" => match stack.leave.take()? {
                Leave::Close => self.close_stack(),
                Leave::Host(host) => {
                    self.stacks.open = None;
                    self.choose_host(Some(host))
                }
            },
            "stack-blank-yes" => {
                if std::mem::take(&mut stack.blank).is_empty() {
                    return Some(Vec::new());
                }
                self.advance()
            }
            "stack-blank-no" => {
                if !std::mem::take(&mut stack.blank).is_empty() {
                    stack.steps.clear();
                }
                Vec::new()
            }
            "stack-save" => self.save_all(None),
            "stack-check" => {
                if stack.busy() {
                    return Some(Vec::new());
                }
                self.error = None;
                self.notice = None;
                self.check_stack().into_iter().collect()
            }
            "stack-deploy" => self.deploy_stack(),
            "stack-restart" | "stack-pull" | "stack-down" if stack.busy() => Vec::new(),
            "stack-restart" => self.start(ComposeAction::Restart).into_iter().collect(),
            "stack-pull" => self.start(ComposeAction::Pull).into_iter().collect(),
            "stack-down" if !stack.confirm_down => {
                stack.confirm_down = true;
                Vec::new()
            }
            "stack-down" => self.start(ComposeAction::Down).into_iter().collect(),
            "stack-down-no" => {
                stack.confirm_down = false;
                Vec::new()
            }
            "stack-env-show" => {
                stack.files[current?].shown = true;
                Vec::new()
            }
            "stack-env-hide" => {
                stack.files[current?].shown = false;
                Vec::new()
            }
            "stack-env-new" => {
                let file = &mut stack.files[current?];
                if file.state == FileState::Absent {
                    file.state = FileState::Ready;
                    file.shown = true;
                    file.set(String::new(), Some(1));
                }
                Vec::new()
            }
            "stack-keep-mine" | "stack-take-theirs" => {
                let index = current?;
                let file = &mut stack.files[index];
                if file.state != FileState::Conflict {
                    return Some(Vec::new());
                }
                let (content, version) = file.theirs.take()?;
                if id == "stack-keep-mine" {
                    file.state = FileState::Ready;
                    file.version = version;
                    self.save_all(Some(index))
                } else {
                    file.original = None;
                    file.load(content, version);
                    let english = self.english;
                    self.stacks.open.as_mut()?.recheck(english);
                    Vec::new()
                }
            }
            _ => return None,
        })
    }

    /// Applique une correction proposée.
    fn fix(&mut self, index: usize, fix: Fix) {
        let english = self.english;
        let Some(stack) = &mut self.stacks.open else {
            return;
        };
        // Une variable manquante s'ajoute au `.env`, créé s'il n'existe pas.
        let index = if matches!(fix, Fix::Variable(_)) {
            let Some(env) = stack.files.iter().position(|f| f.env) else {
                return;
            };
            stack.pane = Pane::File(env);
            stack.files[env].shown = true;
            if stack.files[env].state == FileState::Absent {
                stack.files[env].state = FileState::Ready;
            }
            env
        } else {
            index
        };
        let file = &mut stack.files[index];
        if !matches!(file.state, FileState::Ready | FileState::Conflict) {
            return;
        }
        // Au-delà, l'éditeur de Roselet refuserait le texte.
        if let Some((text, line)) = lint::apply(&file.text, &fix)
            && text.len() <= MAX_FILE
        {
            file.set(text, Some(line));
            stack.verdict = Verdict::None;
            stack.recheck(english);
        }
    }

    /// Ouvre la fiche d'un conteneur de la stack.
    fn open_service(&mut self, id: &str) -> Vec<Request> {
        let found = self
            .stacks
            .open
            .as_ref()
            .and_then(|s| s.services.as_ref())
            .and_then(|s| s.iter().find(|c| c.id == id))
            .cloned();
        let Some(container) = found.filter(|c| is_safe_name(&c.id)) else {
            return Vec::new();
        };
        if !self.containers.iter().any(|c| c.id == container.id) {
            self.containers.push(container.clone());
        }
        self.notice = None;
        self.error = None;
        self.tab = Tab::Containers;
        if self.deploy.is_none() {
            self.form = None;
        }
        let mut requests = self.open_container(container.id);
        requests.extend(self.refresh());
        requests
    }

    pub(crate) fn stacks_view(&self) -> Vec<View> {
        if self.hooks.is_open() {
            return self.hooks_view();
        }
        match &self.stacks.open {
            Some(stack) => self.stack_view(stack),
            None => self.stack_list(),
        }
    }

    /// `running(2), exited(1)` tel que donné par compose, en clair ; vide = arrêtée.
    fn stack_status(&self, status_text: &str) -> (String, Tone) {
        if status_text.is_empty() {
            return (self.tr("Arrêtée", "Stopped").into(), Tone::Neutral);
        }
        let (mut words, mut up, mut other) = (Vec::new(), 0, 0);
        for part in status_text.split(',').map(str::trim) {
            let count = part
                .split_once('(')
                .and_then(|(name, n)| Some((name, n.strip_suffix(')')?.parse::<u32>().ok()?)));
            let Some((name, count)) = count else {
                return (status_text.to_owned(), Tone::Neutral);
            };
            if name == "running" {
                up += count;
            } else {
                other += count;
            }
            let many = count > 1;
            let word = match name {
                "running" => self.tr("en marche", "running"),
                "exited" if many => self.tr("arrêtés", "stopped"),
                "exited" => self.tr("arrêté", "stopped"),
                "restarting" => self.tr("en redémarrage", "restarting"),
                "paused" => self.tr("en pause", "paused"),
                "created" if many => self.tr("créés", "created"),
                "created" => self.tr("créé", "created"),
                other => other,
            };
            words.push((name != "running", format!("{count} {word}")));
        }
        words.sort();
        let words: Vec<String> = words.into_iter().map(|(_, w)| w).collect();
        let tone = match (up, other) {
            (0, _) => Tone::Neutral,
            (_, 0) => Tone::Success,
            _ => Tone::Warning,
        };
        (words.join(", "), tone)
    }

    fn stack_list(&self) -> Vec<View> {
        let git = action(
            "hooks-open",
            Icon::Network,
            self.tr("Git et webhooks", "Git and webhooks"),
            ButtonStyle::Secondary,
            false,
        );
        if self.projects.is_empty() {
            let empty = muted(if self.waiting.contains_key("list") {
                self.tr("Chargement…", "Loading…")
            } else {
                self.tr(
                    "Aucune stack (ou `docker compose` absent du serveur).",
                    "No stack (or `docker compose` missing on the server).",
                )
            });
            return vec![View::Bar {
                start: vec![empty],
                end: vec![git],
            }];
        }
        let column = |title: &str, width| GridColumn {
            title: title.into(),
            width,
        };
        let rows = self.projects.iter().take(150).map(|p| {
            let (label, tone) = self.stack_status(&p.status);
            let act = if tone == Tone::Neutral {
                action(
                    format!("stack-up:{}", p.name),
                    Icon::Play,
                    self.tr("Démarrer", "Start"),
                    ButtonStyle::Primary,
                    true,
                )
            } else {
                action(
                    format!("stack-restart:{}", p.name),
                    Icon::Restart,
                    self.tr("Redémarrer", "Restart"),
                    ButtonStyle::Secondary,
                    true,
                )
            };
            let files = p
                .files
                .iter()
                .map(|f| text(f.clone(), TextStyle::MonoCaption))
                .collect();
            GridRow {
                id: p.name.clone(),
                cells: vec![
                    text(p.name.clone(), TextStyle::Strong),
                    row(vec![status(label, tone)]),
                    View::Lines { children: files },
                    row(vec![act]),
                ],
                selected: false,
                checked: None,
            }
        });
        vec![
            View::Bar {
                start: vec![muted(self.tr(
                    "Cliquez sur une stack pour modifier ses fichiers et la déployer.",
                    "Click a stack to change its files and deploy it.",
                ))],
                end: vec![git],
            },
            card(vec![View::Grid {
                id: "stacks".into(),
                columns: vec![
                    column("Stack", 24),
                    column(self.tr("État", "Status"), 22),
                    column(self.tr("Fichiers", "Files"), 44),
                    column("", 10),
                ],
                rows: rows.collect(),
                check_all: None,
            }]),
        ]
    }

    fn stack_view(&self, stack: &Stack) -> Vec<View> {
        let busy = stack.busy();
        let conflict = stack.files.iter().any(|f| f.state == FileState::Conflict);
        let dirty = stack.dirty();
        let (label, tone) = self.stack_status(&stack.project.status);
        let act = |id: &str, icon, label: &str, style, enabled| View::Action {
            id: id.into(),
            icon,
            label: label.into(),
            style,
            compact: false,
            enabled,
        };
        let mut end = Vec::new();
        if !stack.files.is_empty() {
            end.push(act(
                "stack-check",
                Icon::Check,
                self.tr("Vérifier", "Check"),
                ButtonStyle::Secondary,
                !busy,
            ));
            end.push(act(
                "stack-save",
                Icon::Disk,
                self.tr("Enregistrer", "Save"),
                ButtonStyle::Secondary,
                dirty && !busy && !conflict,
            ));
        }
        end.push(act(
            "stack-deploy",
            Icon::Play,
            if dirty {
                self.tr("Enregistrer et déployer", "Save and deploy")
            } else {
                self.tr("Déployer", "Deploy")
            },
            ButtonStyle::Primary,
            !busy && !conflict,
        ));
        let mut out = vec![View::Bar {
            start: vec![
                action(
                    "stack-close",
                    Icon::Back,
                    self.tr("Retour", "Back"),
                    ButtonStyle::Secondary,
                    true,
                ),
                text(stack.project.name.clone(), TextStyle::Title),
                status(label, tone),
            ],
            end,
        }];
        // Tout est enregistré depuis : la question n'a plus lieu d'être.
        if let Some(leave) = stack.leave.filter(|_| dirty) {
            out.push(self.leave_view(stack, leave));
        }
        if !stack.blank.is_empty() {
            out.push(self.blank_view(stack));
        }
        out.push(self.manage_view(stack, busy));
        if stack.files.is_empty() && self.can(Permission::DockerFiles) {
            let listed: String = stack.project.listed.chars().take(300).collect();
            out.push(View::Notice {
                tone: Tone::Info,
                children: vec![
                    text(
                        self.tr(
                            "Docker ne donne pas l’emplacement du fichier compose de cette stack : elle a été lancée sans fichier gardé sur ce serveur, ou depuis un autre ordinateur. Elle se pilote ici, mais ne s’y modifie pas. Ce que Docker a noté :",
                            "Docker does not tell where the compose file of this stack is: it was started without a file kept on this server, or from another computer. It can be driven here, not changed. What Docker noted:",
                        ),
                        TextStyle::Body,
                    ),
                    text(
                        if listed.trim().is_empty() { "—".into() } else { listed },
                        TextStyle::MonoCaption,
                    ),
                ],
            });
        } else if stack.files.is_empty() {
            out.push(View::Notice {
                tone: Tone::Info,
                children: vec![text(
                    self.tr(
                        "Pour modifier les fichiers de la stack ici, activez « Lire et modifier les fichiers compose et .env » dans la carte Docker de la page Plugins.",
                        "To change the files of the stack here, turn on \u{201c}Read and change the compose and .env files\u{201d} in the Docker card of the Plugins page.",
                    ),
                    TextStyle::Body,
                )],
            });
        }
        out.push(self.pane_tabs(stack));
        match stack.pane {
            Pane::File(index) => out.push(self.file_view(stack, index)),
            Pane::Services => out.push(self.services_view(stack)),
            Pane::Output => out.push(self.output_view(stack)),
        }
        out
    }

    fn blank_view(&self, stack: &Stack) -> View {
        let owner = stack.owner().unwrap_or("?");
        let shown = stack.blank.iter().take(MAX_SHOWN);
        let names = shown.cloned().collect::<Vec<_>>().join(", ");
        let why = if self.english {
            format!(
                "These variables have no value here: {names}. \u{201c}{owner}\u{201d}, which made this stack, may keep them itself, outside the .env file. Docker would replace them with an empty text: a password could be lost for the containers."
            )
        } else {
            format!(
                "Ces variables n’ont pas de valeur ici : {names}. « {owner} », qui a créé cette stack, les garde peut-être lui-même, hors du fichier .env. Docker les remplacerait par du vide : un mot de passe pourrait manquer aux conteneurs."
            )
        };
        View::Notice {
            tone: Tone::Warning,
            children: vec![
                text(why, TextStyle::Body),
                row(vec![
                    button(
                        "stack-blank-yes",
                        self.tr("Déployer quand même", "Deploy anyway"),
                        ButtonStyle::Danger,
                    ),
                    button(
                        "stack-blank-no",
                        self.tr("Annuler", "Cancel"),
                        ButtonStyle::Secondary,
                    ),
                ]),
            ],
        }
    }

    fn leave_view(&self, stack: &Stack, leave: Leave) -> View {
        let names: Vec<&str> = stack
            .files
            .iter()
            .filter(|f| f.dirty())
            .map(File::name)
            .collect();
        View::Notice {
            tone: Tone::Warning,
            children: vec![
                text(
                    format!(
                        "{} {}",
                        self.tr("Modifications non enregistrées :", "Unsaved changes:"),
                        names.join(", ")
                    ),
                    TextStyle::Strong,
                ),
                row(vec![
                    button(
                        "stack-leave-no",
                        self.tr("Continuer l’édition", "Keep editing"),
                        ButtonStyle::Primary,
                    ),
                    button(
                        "stack-leave-yes",
                        match leave {
                            Leave::Close => self.tr("Quitter sans enregistrer", "Leave unsaved"),
                            Leave::Host(_) => {
                                self.tr("Changer d’hôte sans enregistrer", "Change host unsaved")
                            }
                        },
                        ButtonStyle::Danger,
                    ),
                ]),
            ],
        }
    }

    /// Redémarrer, télécharger les images, arrêter et supprimer (confirmé).
    fn manage_view(&self, stack: &Stack, busy: bool) -> View {
        if stack.confirm_down {
            return View::Notice {
                tone: Tone::Warning,
                children: vec![
                    text(
                        self.tr(
                            "Les conteneurs et les réseaux de la stack seront supprimés. Les volumes et les fichiers sont gardés.",
                            "The containers and networks of the stack will be removed. Volumes and files are kept.",
                        ),
                        TextStyle::Body,
                    ),
                    row(vec![
                        button(
                            "stack-down",
                            self.tr("Arrêter et supprimer", "Stop and remove"),
                            ButtonStyle::Danger,
                        ),
                        button(
                            "stack-down-no",
                            self.tr("Annuler", "Cancel"),
                            ButtonStyle::Secondary,
                        ),
                    ]),
                ],
            };
        }
        let act = |id: &str, icon, label: &str, style| View::Action {
            id: id.into(),
            icon,
            label: label.into(),
            style,
            compact: false,
            enabled: !busy,
        };
        View::Wrap {
            children: vec![
                act(
                    "stack-restart",
                    Icon::Restart,
                    self.tr("Redémarrer", "Restart"),
                    ButtonStyle::Secondary,
                ),
                act(
                    "stack-pull",
                    Icon::Download,
                    self.tr("Télécharger les images", "Pull images"),
                    ButtonStyle::Secondary,
                ),
                act(
                    "hooks-link",
                    Icon::Network,
                    self.tr("Git et webhook…", "Git and webhook…"),
                    ButtonStyle::Secondary,
                ),
                act(
                    "stack-down",
                    Icon::Stop,
                    self.tr("Arrêter et supprimer…", "Stop and remove…"),
                    ButtonStyle::Danger,
                ),
            ],
        }
    }

    fn pane_tabs(&self, stack: &Stack) -> View {
        let mut items: Vec<TabItem> = stack
            .files
            .iter()
            .enumerate()
            .map(|(i, file)| TabItem {
                id: format!("file:{i}"),
                label: if file.dirty() {
                    format!("{} •", file.name())
                } else {
                    file.name().to_owned()
                },
                icon: Some(if file.env { Icon::Key } else { Icon::Layers }),
                count: None,
            })
            .collect();
        items.push(TabItem {
            id: "services".into(),
            label: "Services".into(),
            icon: Some(Icon::Container),
            count: stack
                .services
                .as_ref()
                .and_then(|s| u32::try_from(s.len()).ok()),
        });
        items.push(TabItem {
            id: "output".into(),
            label: self.tr("Déploiement", "Deployment").into(),
            icon: Some(Icon::Terminal),
            count: None,
        });
        View::Tabs {
            id: "stack-tab".into(),
            items,
            selected: match stack.pane {
                Pane::File(i) => format!("file:{i}"),
                Pane::Services => "services".into(),
                Pane::Output => "output".into(),
            },
        }
    }

    fn file_view(&self, stack: &Stack, index: usize) -> View {
        let file = &stack.files[index];
        match &file.state {
            FileState::Loading => {
                return muted(self.tr("Lecture du fichier…", "Reading the file…"));
            }
            FileState::Failed(reason) => {
                return View::Notice {
                    tone: Tone::Error,
                    children: vec![
                        text(reason.clone(), TextStyle::Body),
                        text(file.path.clone(), TextStyle::MonoCaption),
                    ]
                    .into_iter()
                    .chain(
                        stack
                            .lost
                            .iter()
                            .map(|path| text(path.clone(), TextStyle::MonoCaption)),
                    )
                    .collect(),
                };
            }
            FileState::Absent => {
                return card(vec![
                    muted(self.tr(
                        "Cette stack n’a pas de fichier .env. Il sert à donner les valeurs des ${VARIABLES} du fichier compose, sans les y écrire.",
                        "This stack has no .env file. It gives the values of the ${VARIABLES} of the compose file, without writing them there.",
                    )),
                    row(vec![action(
                        "stack-env-new",
                        Icon::Plus,
                        self.tr("Créer le fichier .env", "Create the .env file"),
                        ButtonStyle::Primary,
                        false,
                    )]),
                ]);
            }
            FileState::Ready | FileState::Conflict => {}
        }
        if file.env && !file.shown {
            return self.hidden_env(file);
        }
        let problems = stack.all_problems(index);
        let mut main = Vec::new();
        if file.state == FileState::Conflict {
            main.push(self.conflict_view(file));
        }
        let marks = problems
            .iter()
            .filter(|p| p.line > 0)
            .take(200)
            .filter_map(|p| {
                Some(EditorMark {
                    line: u32::try_from(p.line).ok()?,
                    tone: p.tone,
                })
            })
            .collect();
        main.push(View::Editor {
            id: format!("edit:{}", file.number),
            value: file.text.clone(),
            revision: file.revision,
            line: file.line,
            language: if file.env {
                Language::Env
            } else {
                Language::Yaml
            },
            marks,
        });
        let mut under = vec![
            text(
                file.place.as_ref().map_or(&file.path, |p| &p.path).clone(),
                TextStyle::MonoCaption,
            ),
            caption(self.tr(
                "Ctrl+S enregistre, Ctrl+Z annule",
                "Ctrl+S saves, Ctrl+Z undoes",
            )),
        ];
        if let Some(place) = &file.place {
            under.insert(
                1,
                caption(if self.english {
                    format!(
                        "File of \u{201c}{}\u{201d}, which sees it as {}",
                        place.container, file.path
                    )
                } else {
                    format!(
                        "Fichier de « {} », qui le voit comme {}",
                        place.container, file.path
                    )
                }),
            );
        }
        main.push(View::Lines { children: under });
        if file.env {
            main.push(row(vec![button(
                "stack-env-hide",
                self.tr("Masquer les valeurs", "Hide the values"),
                ButtonStyle::Secondary,
            )]));
        }
        let mut side = vec![self.problems_view(stack, file, &problems)];
        if !file.env {
            side.extend(self.variables_view(stack, file));
        }
        side.push(self.options_view(stack));
        View::Split { main, side }
    }

    fn hidden_env(&self, file: &File) -> View {
        let names = lint::env_names(&file.text);
        let mut children = vec![View::Bar {
            start: vec![muted(self.tr(
                "Les valeurs sont masquées : un fichier .env contient souvent des mots de passe.",
                "Values are hidden: a .env file often holds passwords.",
            ))],
            end: vec![button(
                "stack-env-show",
                self.tr("Afficher et modifier", "Show and edit"),
                ButtonStyle::Primary,
            )],
        }];
        let shown = names.iter().take(100).map(|name| {
            row(vec![
                text(name.clone(), TextStyle::Mono),
                caption("••••••••"),
            ])
        });
        children.push(View::Lines {
            children: shown.collect(),
        });
        if names.is_empty() {
            children.push(muted(self.tr("Aucune variable.", "No variable.")));
        }
        card(children)
    }

    fn conflict_view(&self, file: &File) -> View {
        let mut children = vec![text(
            self.tr(
                "Ce fichier a changé sur le serveur depuis son ouverture. Rien n’a été écrit.",
                "This file changed on the server since it was opened. Nothing was written.",
            ),
            TextStyle::Strong,
        )];
        match &file.theirs {
            None if file.waiting.is_some() => children.push(muted(
                self.tr("Lecture de la version du serveur…", "Reading the server version…"),
            )),
            None => children.push(muted(self.tr(
                "La version du serveur n’a pas pu être lue. Copiez votre texte puis rouvrez la stack.",
                "The server version could not be read. Copy your text, then open the stack again.",
            ))),
            Some((theirs, _)) => {
                match theirs {
                    Some(theirs) => {
                        children.push(caption(self.tr(
                            "− serveur, + votre texte",
                            "− server, + your text",
                        )));
                        children.push(View::Log {
                            lines: difference(theirs, &file.text, self.english),
                        });
                    }
                    None => children.push(muted(self.tr(
                        "Le fichier a été supprimé du serveur.",
                        "The file was deleted from the server.",
                    ))),
                }
                children.push(row(vec![
                    button(
                        "stack-take-theirs",
                        self.tr("Reprendre celui du serveur", "Take the server version"),
                        ButtonStyle::Secondary,
                    ),
                    button(
                        "stack-keep-mine",
                        self.tr("Écraser avec mon texte", "Overwrite with my text"),
                        ButtonStyle::Danger,
                    ),
                ]));
            }
        }
        View::Notice {
            tone: Tone::Warning,
            children,
        }
    }

    fn problems_view(&self, stack: &Stack, file: &File, problems: &[Problem]) -> View {
        let errors = problems.iter().filter(|p| p.tone == Tone::Error).count();
        let warnings = problems.len() - errors;
        let mut pills = Vec::new();
        if errors > 0 {
            let word = match (self.english, errors) {
                (false, 1) => "erreur",
                (false, _) => "erreurs",
                (true, 1) => "error",
                (true, _) => "errors",
            };
            pills.push(status(format!("{errors} {word}"), Tone::Error));
        }
        if warnings > 0 {
            let word = match (self.english, warnings) {
                (false, 1) => "avertissement",
                (false, _) => "avertissements",
                (true, 1) => "warning",
                (true, _) => "warnings",
            };
            pills.push(status(format!("{warnings} {word}"), Tone::Warning));
        }
        let mut children = vec![View::Bar {
            start: vec![text(self.tr("Vérification", "Check"), TextStyle::Strong)],
            end: Vec::new(),
        }];
        if !pills.is_empty() {
            children.push(View::Wrap { children: pills });
        }
        // Dit clairement qui a vérifié : le plugin pendant la frappe, ou Docker.
        let server = match &stack.verdict {
            _ if file.env => None,
            Verdict::Running(_) => Some((
                self.tr("Vérification par Docker…", "Docker is checking…"),
                TextStyle::Caption,
            )),
            Verdict::Done(found, _) if !found.iter().any(|p| p.tone == Tone::Error) => Some((
                self.tr("Fichier accepté par Docker.", "File accepted by Docker."),
                TextStyle::Success,
            )),
            Verdict::Done(..) => None,
            Verdict::None if stack.long() => Some((
                self.tr(
                    "Fichier long : pas de vérification pendant la frappe. « Vérifier » demande l’avis de Docker.",
                    "Long file: no check while typing. \u{201c}Check\u{201d} asks Docker.",
                ),
                TextStyle::Caption,
            )),
            Verdict::None if problems.is_empty() => Some((
                self.tr(
                    "Rien à signaler. « Vérifier » demande aussi l’avis de Docker.",
                    "Nothing to report. \u{201c}Check\u{201d} also asks Docker.",
                ),
                TextStyle::Caption,
            )),
            Verdict::None => None,
        };
        if let Some((line, style)) = server {
            children.push(text(line, style));
        } else if problems.is_empty() {
            children.push(caption(self.tr("Rien à signaler.", "Nothing to report.")));
        }
        for (i, problem) in problems.iter().enumerate().take(MAX_SHOWN) {
            let end = if problem.line > 0 {
                vec![button(
                    format!("problem-go:{}:{i}", stack.generation),
                    format!("{} {}", self.tr("Ligne", "Line"), problem.line),
                    ButtonStyle::Ghost,
                )]
            } else {
                Vec::new()
            };
            let mut inside = vec![
                View::Bar {
                    start: vec![text(problem.title.clone(), TextStyle::Strong)],
                    end,
                },
                text(problem.detail.clone(), TextStyle::Muted),
            ];
            if let Some((_, label)) = &problem.fix {
                inside.push(row(vec![button(
                    format!("problem-fix:{}:{i}", stack.generation),
                    label,
                    ButtonStyle::Secondary,
                )]));
            }
            children.push(View::Notice {
                tone: problem.tone,
                children: inside,
            });
        }
        if problems.len() > MAX_SHOWN {
            let more = problems.len() - MAX_SHOWN;
            children.push(caption(if self.english {
                format!("… and {more} more")
            } else {
                format!("… et {more} de plus")
            }));
        }
        card(children)
    }

    fn variables_view(&self, stack: &Stack, file: &File) -> Option<View> {
        if stack.long() {
            return None;
        }
        let names = stack.env_names()?;
        let used = lint::variables(&file.text);
        if used.is_empty() {
            return None;
        }
        let mut children = vec![text(
            self.tr("Variables du fichier", "Variables of the file"),
            TextStyle::Strong,
        )];
        for variable in used.iter().take(MAX_SHOWN) {
            let (label, tone) = if names.contains(&variable.name) {
                (self.tr("dans le .env", "in .env"), Tone::Success)
            } else if variable.default {
                (self.tr("valeur par défaut", "default value"), Tone::Neutral)
            } else {
                (self.tr("manquante", "missing"), Tone::Warning)
            };
            children.push(View::Bar {
                start: vec![text(variable.name.clone(), TextStyle::Mono)],
                end: vec![status(label, tone)],
            });
        }
        if used.len() > MAX_SHOWN {
            children.push(caption(format!("… +{}", used.len() - MAX_SHOWN)));
        }
        Some(card(children))
    }

    fn options_view(&self, stack: &Stack) -> View {
        let mut children = vec![text(
            self.tr("Options de déploiement", "Deployment options"),
            TextStyle::Strong,
        )];
        for (option, word) in OPTIONS {
            let label = match option {
                ComposeOption::PullAlways => {
                    self.tr("Chercher des images plus récentes", "Look for newer images")
                }
                ComposeOption::Build => {
                    self.tr("Reconstruire les images locales", "Rebuild local images")
                }
                ComposeOption::ForceRecreate => {
                    self.tr("Recréer tous les conteneurs", "Recreate every container")
                }
                ComposeOption::RemoveOrphans => self.tr(
                    "Supprimer les services retirés du fichier",
                    "Remove services no longer in the file",
                ),
            };
            children.push(View::Toggle {
                id: format!("option:{word}"),
                label: label.into(),
                value: stack.options.contains(&option),
            });
        }
        card(children)
    }

    fn services_view(&self, stack: &Stack) -> View {
        let Some(services) = &stack.services else {
            return muted(self.tr("Chargement…", "Loading…"));
        };
        if services.is_empty() {
            return card(vec![muted(self.tr(
                "Aucun conteneur : la stack n’est pas déployée.",
                "No container: the stack is not deployed.",
            ))]);
        }
        let column = |title: &str, width| GridColumn {
            title: title.into(),
            width,
        };
        let rows = services.iter().take(150).map(|c| {
            let (label, tone) = self.state_of(c);
            GridRow {
                id: c.id.clone(),
                cells: vec![
                    View::Lines {
                        children: vec![
                            text(c.name.clone(), TextStyle::Strong),
                            text(short(&c.id), TextStyle::MonoCaption),
                        ],
                    },
                    row(vec![status(label, tone)]),
                    text(c.image.clone(), TextStyle::MonoCaption),
                    text(c.ports.clone(), TextStyle::MonoCaption),
                ],
                selected: false,
                checked: None,
            }
        });
        card(vec![
            caption(self.tr(
                "Un clic ouvre la fiche du conteneur (journal, réglages, processus).",
                "A click opens the container (log, settings, processes).",
            )),
            View::Grid {
                id: "services".into(),
                columns: vec![
                    column(self.tr("Conteneur", "Container"), 28),
                    column(self.tr("État", "State"), 20),
                    column("Image", 28),
                    column("Ports", 24),
                ],
                rows: rows.collect(),
                check_all: None,
            },
        ])
    }

    /// Dernière commande, conteneurs en place et lancements passés.
    fn output_view(&self, stack: &Stack) -> View {
        let mut main = Vec::new();
        if let Some(run) = &stack.run {
            main.push(self.run_view(run));
        }
        main.extend(self.past_view(stack));
        main.push(self.deployed_view(stack));
        View::Split {
            main,
            side: vec![self.options_view(stack)],
        }
    }

    fn run_view(&self, run: &Run) -> View {
        let (label, tone) = match &run.end {
            End::Running => (self.tr("En cours…", "Running…").to_owned(), Tone::Info),
            End::Done => (self.tr("Réussi", "Succeeded").to_owned(), Tone::Success),
            End::Failed(reason) => (
                format!("{} : {reason}", self.tr("Échec", "Failed")),
                Tone::Error,
            ),
        };
        let mut lines = run.log.all().to_vec();
        if lines.is_empty() {
            lines.push(match run.end {
                End::Running => self
                    .tr("En attente de la sortie…", "Waiting for output…")
                    .into(),
                _ => self.tr("(aucune sortie)", "(no output)").into(),
            });
        }
        card(vec![
            row(vec![status(label, tone)]),
            text(run.command.clone(), TextStyle::Mono),
            View::Log { lines },
        ])
    }

    pub(crate) fn when(&self, time: i64) -> String {
        match &self.stacks.clock {
            Some(clock) if time > 0 => clock.describe(time, self.english),
            _ => "—".into(),
        }
    }

    /// Ce qui tourne depuis le dernier déploiement, fait ici ou par un autre outil.
    fn deployed_view(&self, stack: &Stack) -> View {
        let title = text(
            self.tr("Conteneurs en place", "Containers in place"),
            TextStyle::Strong,
        );
        let Some(services) = &stack.services else {
            return card(vec![title, muted(self.tr("Chargement…", "Loading…"))]);
        };
        let Some(last) = services.iter().map(|c| c.created).max() else {
            return card(vec![
                title,
                muted(self.tr(
                    "Aucun conteneur : la stack n’est pas déployée.",
                    "No container: the stack is not deployed.",
                )),
            ]);
        };
        let column = |title: &str, width| GridColumn {
            title: title.into(),
            width,
        };
        let mut sorted: Vec<&Container> = services.iter().collect();
        sorted.sort_by_key(|c| std::cmp::Reverse(c.created));
        let rows = sorted.into_iter().take(50).map(|c| GridRow {
            id: c.id.clone(),
            cells: vec![
                text(c.name.clone(), TextStyle::Strong),
                text(c.image.clone(), TextStyle::MonoCaption),
                text(self.when(c.created), TextStyle::Body),
            ],
            selected: false,
            checked: None,
        });
        card(vec![
            title,
            text(
                format!(
                    "{} {}",
                    self.tr("Dernier changement :", "Last change:"),
                    self.when(last)
                ),
                TextStyle::Body,
            ),
            caption(self.tr(
                "Un déploiement qui n’a rien changé ne crée pas de conteneur : il n’apparaît pas ici.",
                "A deployment that changed nothing creates no container: it does not show here.",
            )),
            View::Grid {
                id: "services".into(),
                columns: vec![
                    column(self.tr("Conteneur", "Container"), 34),
                    column("Image", 34),
                    column(self.tr("Créé", "Created"), 32),
                ],
                rows: rows.collect(),
                check_all: None,
            },
        ])
    }

    fn past_view(&self, stack: &Stack) -> Option<View> {
        let mine = |p: &&Past| p.project == stack.project.name;
        let rows: Vec<View> = self
            .stacks
            .past
            .iter()
            .filter(mine)
            .take(MAX_PAST_SHOWN)
            .map(|p| {
                let action = match p.action {
                    ComposeAction::Up => self.tr("Déploiement", "Deployment"),
                    ComposeAction::Down => self.tr("Arrêt et suppression", "Stop and removal"),
                    ComposeAction::Restart => self.tr("Redémarrage", "Restart"),
                    _ => self.tr("Téléchargement des images", "Image pull"),
                };
                let (label, tone) = if p.seen {
                    (self.tr("Autre outil", "Another tool"), Tone::Info)
                } else if p.ok {
                    (self.tr("Réussi", "Succeeded"), Tone::Success)
                } else {
                    (self.tr("Échec", "Failed"), Tone::Error)
                };
                View::Bar {
                    start: vec![text(action, TextStyle::Body), status(label, tone)],
                    end: vec![muted(self.when(p.time))],
                }
            })
            .collect();
        if rows.is_empty() {
            return None;
        }
        let mut children = vec![text(self.tr("Historique", "History"), TextStyle::Strong)];
        children.push(caption(self.tr(
            "Les commandes lancées d’ici, et les déploiements d’un autre outil reconnus à leurs conteneurs neufs. Docker ne garde pas les plus anciens ; plusieurs faits entre deux ouvertures du plugin ne comptent que pour un.",
            "The commands run from here, and the deployments of another tool, recognised by their new containers. Docker does not keep the older ones; several made between two openings of the plugin count as one.",
        )));
        children.extend(rows);
        Some(card(children))
    }
}

/// Variables que `docker compose config` dit sans valeur.
fn blank_variables(output: &str) -> Vec<String> {
    let mut names: Vec<String> = output
        .lines()
        .filter(|l| l.contains("variable is not set"))
        .filter_map(|l| l.split_once("The ")?.1.split_once(" variable is not set"))
        .map(|(name, _)| name.trim_matches(['\\', '"']).to_owned())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Lignes différentes entre deux textes, avec le numéro de ligne de chaque endroit.
fn difference(theirs: &str, mine: &str, english: bool) -> Vec<String> {
    let theirs = theirs.replace("\r\n", "\n");
    let old: Vec<&str> = theirs.lines().collect();
    let new: Vec<&str> = mine.lines().collect();
    let same = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let tail = old[same..]
        .iter()
        .rev()
        .zip(new[same..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (a, b) = (&old[same..old.len() - tail], &new[same..new.len() - tail]);
    // Plus longue suite commune ; trop de lignes : tout le morceau est montré.
    let wide = b.len() + 1;
    let compared = a.len() * b.len() <= MAX_COMPARED;
    let mut common = vec![0_u32; if compared { (a.len() + 1) * wide } else { 0 }];
    if compared {
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                common[i * wide + j] = if a[i] == b[j] {
                    common[(i + 1) * wide + j + 1] + 1
                } else {
                    common[(i + 1) * wide + j].max(common[i * wide + j + 1])
                };
            }
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    let mut inside = false;
    while i < a.len() || j < b.len() {
        if out.len() >= MAX_DIFF {
            out.push("…".into());
            break;
        }
        if compared && i < a.len() && j < b.len() && a[i] == b[j] {
            (i, j, inside) = (i + 1, j + 1, false);
            continue;
        }
        if !inside {
            let word = if english { "line" } else { "ligne" };
            out.push(format!("{word} {}", same + j + 1));
            inside = true;
        }
        let remove = i < a.len()
            && (j >= b.len()
                || !compared
                || common[(i + 1) * wide + j] >= common[i * wide + j + 1]);
        if remove {
            out.push(format!("− {}", a[i]));
            i += 1;
        } else {
            out.push(format!("+ {}", b[j]));
            j += 1;
        }
    }
    if out.is_empty() {
        out.push(
            if english {
                "only the line endings differ"
            } else {
                "seules les fins de ligne diffèrent"
            }
            .into(),
        );
    }
    out
}

/// Problèmes lus dans la sortie de `docker compose config` : une erreur (la dernière ligne la
/// donne), ou des avertissements (`level=warning msg="…"`).
fn verdict(output: &str, ok: bool, one_file: bool, english: bool) -> Vec<Problem> {
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    let mut seen = BTreeSet::new();
    for line in output.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some((_, message)) = line.split_once("level=warning msg=") {
            let message = message
                .trim_matches('"')
                .replace("\\\"", "\"")
                .replace("\\\\", "\\");
            if seen.insert(message.clone()) {
                warnings.push(message);
            }
        } else {
            errors.push(line.to_owned());
        }
    }
    let problem = |tone, title: &str, detail: String| Problem {
        tone,
        line: if one_file { line_of(&detail) } else { 0 },
        title: title.to_owned(),
        detail: detail.chars().take(600).collect(),
        fix: None,
    };
    let mut out = Vec::new();
    if !ok {
        let detail = if errors.is_empty() {
            if english {
                "no message"
            } else {
                "aucun message"
            }
            .to_owned()
        } else {
            let from = errors.len().saturating_sub(4);
            errors[from..].join("\n")
        };
        let title = if english {
            "Refused by Docker"
        } else {
            "Refusé par Docker"
        };
        out.push(problem(Tone::Error, title, detail));
    }
    let title = if english {
        "Docker warning"
    } else {
        "Avertissement de Docker"
    };
    out.extend(
        warnings
            .into_iter()
            .take(MAX_SHOWN)
            .map(|w| problem(Tone::Warning, title, w)),
    );
    out
}

/// Numéro de ligne cité par un message YAML (`yaml: line 12: …`), sinon 0.
fn line_of(message: &str) -> usize {
    message
        .split_once("line ")
        .map(|(_, rest)| {
            rest.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use roselet_plugin_sdk::Plugin as _;
    use roselet_plugin_sdk::api::{Event, Response};

    use super::*;

    const COMPOSE: &str = "services:\n  web:\n    image: nginx:1.27\n    environment:\n      PASS: ${PASS}\n      TOKEN: ${TOKEN}\n";
    const LS: &str = r#"[{"Name":"web","Status":"running(2), exited(1)","ConfigFiles":"/srv/web/compose.yml"},
        {"Name":"../x","Status":"","ConfigFiles":"/etc/passwd"}]"#;

    fn plugin(files: bool) -> (DockerPlugin, Response) {
        let mut plugin = DockerPlugin::default();
        let mut granted = vec![Permission::Docker];
        if files {
            granted.push(Permission::DockerFiles);
        }
        plugin.handle(Event::Init {
            api: "0.5".into(),
            lang: "fr".into(),
            granted,
            docker_hosts: vec![4, 5],
        });
        select(&mut plugin, "host", "#4");
        let response = select(&mut plugin, "tab", "tab-compose");
        let list = compose_id(&response);
        let response = output(&mut plugin, &list, 0, LS, "");
        (plugin, response)
    }

    /// Stack `web` ouverte, ses deux fichiers lus.
    fn opened() -> DockerPlugin {
        let (mut plugin, _) = plugin(true);
        let response = ui(
            &mut plugin,
            UiEvent::Row {
                id: "stacks".into(),
                row: "web".into(),
            },
        );
        let reads = reads(&response);
        assert_eq!(reads.len(), 2);
        assert_eq!(reads[0].1, "/srv/web/compose.yml");
        assert_eq!(reads[1].1, "/srv/web/.env");
        file(&mut plugin, &reads[0].0, Some(COMPOSE), "v1");
        file(&mut plugin, &reads[1].0, Some("PASS=s3cret\n"), "e1");
        plugin
    }

    fn ui(plugin: &mut DockerPlugin, event: UiEvent) -> Response {
        plugin.handle(Event::Ui(event))
    }

    fn click(plugin: &mut DockerPlugin, id: &str) -> Response {
        ui(plugin, UiEvent::Click { id: id.into() })
    }

    fn select(plugin: &mut DockerPlugin, id: &str, value: &str) -> Response {
        ui(
            plugin,
            UiEvent::Select {
                id: id.into(),
                value: value.into(),
            },
        )
    }

    fn output(plugin: &mut DockerPlugin, id: &str, code: u32, out: &str, err: &str) -> Response {
        plugin.handle(Event::DockerOutput {
            id: id.into(),
            status: Some(code),
            stdout: out.into(),
            stderr: err.into(),
            truncated: false,
        })
    }

    fn file(plugin: &mut DockerPlugin, id: &str, content: Option<&str>, version: &str) -> Response {
        plugin.handle(Event::StackFile {
            id: id.into(),
            file: String::new(),
            content: content.map(str::to_owned),
            version: content.map(|_| version.to_owned()),
            place: None,
        })
    }

    fn saved(plugin: &mut DockerPlugin, id: &str, version: &str) -> Response {
        plugin.handle(Event::StackSaved {
            id: id.into(),
            file: String::new(),
            version: version.into(),
        })
    }

    fn end(plugin: &mut DockerPlugin, id: &str, error: &str) -> Response {
        plugin.handle(Event::DockerEnd {
            id: id.into(),
            error: Some(error.into()),
        })
    }

    fn compose_id(response: &Response) -> String {
        composes(response).remove(0).0
    }

    /// Commandes compose : identifiant, action, brouillon.
    fn composes(response: &Response) -> Vec<(String, ComposeAction, Option<ComposeDraft>)> {
        response
            .requests
            .iter()
            .filter_map(|r| match r {
                Request::DockerCompose {
                    id, action, draft, ..
                } => Some((id.clone(), *action, draft.clone())),
                _ => None,
            })
            .collect()
    }

    fn reads(response: &Response) -> Vec<(String, String)> {
        response
            .requests
            .iter()
            .filter_map(|r| match r {
                Request::StackRead { id, file, .. } => Some((id.clone(), file.clone())),
                _ => None,
            })
            .collect()
    }

    /// Écritures : identifiant, fichier, texte, empreinte attendue.
    fn writes(response: &Response) -> Vec<(String, String, String, Option<String>)> {
        response
            .requests
            .iter()
            .filter_map(|r| match r {
                Request::StackWrite {
                    id,
                    file,
                    content,
                    version,
                    ..
                } => Some((id.clone(), file.clone(), content.clone(), version.clone())),
                _ => None,
            })
            .collect()
    }

    fn page(plugin: &mut DockerPlugin) -> String {
        format!("{:?}", plugin.view())
    }

    /// Identifiant, texte et ligne de l'éditeur affiché.
    fn editor(view: &View) -> Option<(String, String, Option<u32>)> {
        if let View::Editor {
            id, value, line, ..
        } = view
        {
            return Some((id.clone(), value.clone(), *line));
        }
        view.children().into_iter().find_map(editor)
    }

    fn button_like(view: &View, start: &str) -> Option<String> {
        if let View::Button { id, .. } = view
            && id.starts_with(start)
        {
            return Some(id.clone());
        }
        view.children()
            .into_iter()
            .find_map(|c| button_like(c, start))
    }

    fn write_in_editor(plugin: &mut DockerPlugin, value: &str) -> Response {
        let (id, ..) = editor(&plugin.view()).expect("un éditeur affiché");
        ui(
            plugin,
            UiEvent::Input {
                id,
                value: value.into(),
            },
        )
    }

    #[test]
    fn stacks_are_listed_and_a_removed_one_can_be_started_again() {
        let (mut plugin, response) = plugin(true);
        let shown = format!("{:?}", response.view);
        assert!(shown.contains("2 en marche, 1 arrêté"), "{shown}");
        assert!(!shown.contains("passwd"));
        let response = click(&mut plugin, "refresh");
        output(&mut plugin, &compose_id(&response), 0, "[]", "");
        assert!(page(&mut plugin).contains("Arrêtée"));
        let response = click(&mut plugin, "stack-up:web");
        let up = composes(&response);
        assert_eq!(up.last().unwrap().1, ComposeAction::Up);
        // Une stack inconnue n'est jamais lancée.
        let (mut plugin, _) = self::plugin(true);
        assert!(composes(&click(&mut plugin, "stack-up:other")).is_empty());
    }

    #[test]
    fn env_values_stay_hidden_until_asked_and_a_missing_variable_is_added() {
        let mut plugin = opened();
        let shown = page(&mut plugin);
        assert!(shown.contains("TOKEN") && shown.contains("manquante"));
        select(&mut plugin, "stack-tab", "file:1");
        let shown = page(&mut plugin);
        assert!(shown.contains("PASS") && !shown.contains("s3cret"));
        click(&mut plugin, "stack-env-show");
        assert!(page(&mut plugin).contains("s3cret"));
        click(&mut plugin, "stack-env-hide");
        select(&mut plugin, "stack-tab", "file:0");
        let fix = button_like(&plugin.view(), "problem-fix:").unwrap();
        click(&mut plugin, &fix);
        let (_, text, line) = editor(&plugin.view()).unwrap();
        assert_eq!(text, "PASS=s3cret\nTOKEN=\n");
        assert_eq!(line, Some(2));
        // Le même bouton, d'une page plus ancienne : ignoré.
        click(&mut plugin, &fix);
        assert_eq!(editor(&plugin.view()).unwrap().1, text);
    }

    /// Stack `web` d'un outil dans un conteneur.
    fn managed() -> DockerPlugin {
        let (mut plugin, _) = plugin(true);
        let row = "web".into();
        let response = ui(
            &mut plugin,
            UiEvent::Row {
                id: "stacks".into(),
                row,
            },
        );
        for ((id, path), content) in reads(&response).into_iter().zip([COMPOSE, "PASS=x\n"]) {
            plugin.handle(Event::StackFile {
                id,
                content: Some(content.into()),
                version: Some("v1".into()),
                place: Some(StackPlace {
                    path: path.replace("/srv/", "/opt/dockhand/stacks/"),
                    container: "dockhand".into(),
                }),
                file: path,
            });
        }
        plugin
    }

    const BLANK: &str = r#"time="2026-12-26T05:00:00+01:00" level=warning msg="The \"TOKEN\" variable is not set. Defaulting to a blank string.""#;

    #[test]
    fn the_real_file_is_shown_and_blank_variables_stop_the_deployment() {
        let mut plugin = managed();
        let shown = page(&mut plugin);
        assert!(shown.contains("/opt/dockhand/stacks/web/compose.yml"));
        assert!(shown.contains("Fichier de « dockhand », qui le voit comme /srv/web/compose.yml"));
        for answer in ["stack-blank-no", "stack-blank-yes"] {
            let check = click(&mut plugin, "stack-deploy");
            let waiting = output(&mut plugin, &compose_id(&check), 0, "", BLANK);
            assert!(waiting.requests.is_empty());
            assert!(page(&mut plugin).contains("Ces variables n’ont pas de valeur ici : TOKEN."));
            let next = composes(&click(&mut plugin, answer));
            if answer == "stack-blank-yes" {
                assert_eq!(next[0].1, ComposeAction::Up);
                assert!(
                    page(&mut plugin).contains("-f /opt/dockhand/stacks/web/compose.yml up -d")
                );
            } else {
                assert!(next.is_empty());
                assert!(!page(&mut plugin).contains("n’ont pas de valeur ici"));
            }
        }
        // Une stack ordinaire se déploie comme dans un terminal.
        let mut plugin = opened();
        let check = click(&mut plugin, "stack-deploy");
        let up = output(&mut plugin, &compose_id(&check), 0, "", BLANK);
        assert_eq!(composes(&up)[0].1, ComposeAction::Up);
    }

    /// Réponse à la demande `/info` ou `/containers` d'une réponse du plugin.
    fn reply(plugin: &mut DockerPlugin, from: &Response, path: &str, body: &str) -> Response {
        let id = from.requests.iter().find_map(|r| match r {
            Request::Docker { id, path: p, .. } if p.starts_with(path) => Some(id.clone()),
            _ => None,
        });
        plugin.handle(Event::DockerReply {
            id: id.expect("une demande"),
            status: 200,
            body: body.into(),
        })
    }

    #[test]
    fn past_deployments_are_dated_and_their_output_survives_closing() {
        const NOW: &str = r#"{"SystemTime":"2026-12-26T05:10:00.5+01:00"}"#;
        let (mut plugin, _) = plugin(true);
        plugin.granted.push(Permission::Storage);
        let open = |plugin: &mut DockerPlugin| {
            let row = "web".into();
            ui(
                plugin,
                UiEvent::Row {
                    id: "stacks".into(),
                    row,
                },
            )
        };
        let response = open(&mut plugin);
        assert!(response.requests.contains(&Request::StorageGet {
            key: "runs:4".into()
        }));
        plugin.handle(Event::Stored {
            key: "runs:4".into(),
            value: Some(r#"[{"p":"web","a":"restart","ok":false,"t":1797998400},{"p":"autre","a":"up","ok":true,"t":1}]"#.into()),
        });
        // Déployée par un autre outil : date des conteneurs.
        reply(&mut plugin, &response, "/info", NOW);
        let list = r#"[{"Id":"aaaa1111","Names":["/web-1"],"Image":"nginx","State":"running","Status":"Up 2 days","Created":1798085400}]"#;
        reply(&mut plugin, &response, "/containers/json", list);
        select(&mut plugin, "stack-tab", "output");
        let shown = page(&mut plugin);
        assert!(
            shown.contains("Dernier changement : 24/12/2026 05:10 · il y a 2 j"),
            "{shown}"
        );
        assert!(
            shown.contains("Redémarrage")
                && !shown.contains("Téléchargement des images\", style: Body")
        );

        // Lancée d'ici puis refermée : la fin est vue, retenue, et la sortie retrouvée.
        let id = compose_id(&click(&mut plugin, "stack-restart"));
        let _ = click(&mut plugin, "stack-close");
        plugin.handle(Event::DockerData {
            id: id.clone(),
            data: "web-1 Started\n".into(),
        });
        let done = output(&mut plugin, &id, 0, "", "");
        let stored = reply(&mut plugin, &done, "/info", NOW);
        let saved = stored.requests.iter().find_map(|r| match r {
            Request::StorageSet { key, value } if key == "runs:4" => value.clone(),
            _ => None,
        });
        let saved = history::load(&saved.expect("retenu"));
        assert_eq!(saved.len(), 3);
        assert!(saved[0].ok && saved[0].project == "web");
        open(&mut plugin);
        select(&mut plugin, "stack-tab", "output");
        let shown = page(&mut plugin);
        assert!(shown.contains("web-1 Started") && shown.contains("à l’instant"));
    }

    #[test]
    fn a_stack_kept_on_another_machine_says_so() {
        let (mut plugin, _) = plugin(true);
        let row = "web".into();
        let response = ui(
            &mut plugin,
            UiEvent::Row {
                id: "stacks".into(),
                row,
            },
        );
        for (id, _) in reads(&response) {
            end(
                &mut plugin,
                &id,
                "stack file: no such folder on this server",
            );
        }
        assert!(page(&mut plugin).contains("Ce fichier n’est pas sur ce serveur,"));
        click(&mut plugin, "stack-restart");
        assert!(page(&mut plugin).contains("docker compose -p web restart"));
    }

    /// Stack `web` notée par Docker avec deux emplacements : l'ancien d'abord, le conteneur le
    /// plus récent porte le nouveau.
    fn moved() -> (DockerPlugin, Response) {
        const TWO: &str = r#"[{"Name":"web","Status":"running(2)","ConfigFiles":"/old/web/compose.yaml,/new/web/compose.yaml"}]"#;
        let (mut plugin, _) = plugin(true);
        plugin.projects_read(crate::projects(&serde_json::from_str(TWO).unwrap()));
        let container = |id: &str, created: i64, file: &str| {
            serde_json::json!({"Id": id, "Names": [format!("/{id}")], "State": "running", "Created": created,
                "Labels": {"com.docker.compose.project": "web", "com.docker.compose.project.config_files": file}})
        };
        plugin.containers = crate::containers(&serde_json::json!([
            container("a1", 100, "/old/web/compose.yaml"),
            container("b2", 200, "/new/web/compose.yaml"),
        ]));
        let row = "web".into();
        let id = "stacks".into();
        let response = ui(&mut plugin, UiEvent::Row { id, row });
        (plugin, response)
    }

    #[test]
    fn a_moved_stack_opens_the_files_of_its_last_deployment() {
        let (mut plugin, response) = moved();
        let paths: Vec<String> = reads(&response).into_iter().map(|r| r.1).collect();
        assert_eq!(paths, ["/new/web/compose.yaml", "/new/web/.env"]);
        for (id, _) in reads(&response) {
            file(&mut plugin, &id, Some(COMPOSE), "v1");
        }
        let check = click(&mut plugin, "stack-deploy");
        let up = output(&mut plugin, &compose_id(&check), 0, "", "");
        assert!(
            up.requests
                .iter()
                .any(|r| matches!(r, Request::DockerCompose { files, .. }
            if *files == ["/new/web/compose.yaml"]))
        );
    }

    #[test]
    fn files_not_found_fall_back_to_the_older_place() {
        const LOST: &str = "stack file: no such folder on this server";
        let (mut plugin, response) = moved();
        let again = end(&mut plugin, &reads(&response)[0].0, LOST);
        let found = reads(&again);
        assert_eq!(found[0].1, "/old/web/compose.yaml");
        // Réponse en retard pour l'ancien .env : elle n'est plus attendue.
        end(&mut plugin, &reads(&response)[1].0, LOST);
        assert!(reads(&end(&mut plugin, &found[0].0, LOST)).is_empty());
        let shown = page(&mut plugin);
        assert!(shown.contains("/new/web/compose.yaml") && shown.contains("/old/web/compose.yaml"));
    }

    #[test]
    fn a_stack_without_a_usable_path_does_not_blame_the_permission() {
        const PIPED: &str =
            r#"[{"Name":"web","Status":"running(1)","ConfigFiles":"C:\\jeux\\compose.yml"}]"#;
        let (mut plugin, _) = plugin(true);
        plugin.projects_read(crate::projects(&serde_json::from_str(PIPED).unwrap()));
        let row = "web".into();
        let id = "stacks".into();
        ui(&mut plugin, UiEvent::Row { id, row });
        let shown = page(&mut plugin);
        assert!(shown.contains("Docker ne donne pas l’emplacement") && shown.contains("jeux"));
        assert!(!shown.contains("carte Docker"));
    }

    #[test]
    fn back_from_a_service_returns_to_the_stack_and_its_unsaved_text() {
        let mut plugin = opened();
        write_in_editor(&mut plugin, "services: {}\n");
        let list = serde_json::json!([{"Id": "a1", "Names": ["/a1"], "State": "running",
            "Labels": {"com.docker.compose.project": "web"}}]);
        plugin.services_read(crate::containers(&list));
        let (id, row) = ("services".into(), "a1".into());
        ui(&mut plugin, UiEvent::Row { id, row });
        assert!(plugin.tab == Tab::Containers && plugin.detail.is_some());
        click(&mut plugin, "close");
        assert_eq!(plugin.tab, Tab::Compose);
        let stack = plugin.stacks.open.as_ref().unwrap();
        assert!(stack.dirty() && stack.files[0].text == "services: {}\n");
    }

    #[test]
    fn deployments_of_another_tool_are_remembered() {
        let (mut plugin, _) = plugin(true);
        let web = |created: i64| {
            crate::containers(
                &serde_json::json!([{"Id": "a1", "Names": ["/a1"], "Created": created,
                "Labels": {"com.docker.compose.project": "web"}}]),
            )
        };
        assert!(
            plugin.note_deployments(Some(&web(1000))).is_none(),
            "liste pas encore lue"
        );
        plugin.history_read("runs:4", None);
        assert!(plugin.note_deployments(Some(&web(1000))).is_some());
        assert!(
            plugin.note_deployments(Some(&web(1000))).is_none(),
            "déjà noté"
        );
        assert!(
            plugin.note_deployments(Some(&web(1100))).is_some(),
            "même déploiement"
        );
        assert!(plugin.note_deployments(Some(&web(9000))).is_some());
        let times: Vec<i64> = plugin.stacks.past.iter().map(|p| p.time).collect();
        assert_eq!(times, [9000, 1100]);
        assert_eq!(
            history::load(&history::save(&plugin.stacks.past)),
            plugin.stacks.past
        );
    }

    #[test]
    fn deploying_saves_the_env_checks_then_saves_and_starts() {
        let mut plugin = opened();
        let changed = COMPOSE.replace("1.27", "1.28");
        write_in_editor(&mut plugin, &changed);
        select(&mut plugin, "stack-tab", "file:1");
        click(&mut plugin, "stack-env-show");
        write_in_editor(&mut plugin, "PASS=a\nTOKEN=b\n");
        ui(
            &mut plugin,
            UiEvent::Toggle {
                id: "option:--build".into(),
                value: true,
            },
        );
        let response = click(&mut plugin, "stack-deploy");
        let env = writes(&response);
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].1, "/srv/web/.env");
        assert_eq!(env[0].3.as_deref(), Some("e1"));
        // Un second clic pendant ce temps ne lance rien.
        assert!(click(&mut plugin, "stack-deploy").requests.is_empty());
        let response = saved(&mut plugin, &env[0].0, "e2");
        let check = composes(&response).remove(0);
        assert_eq!(check.1, ComposeAction::Config);
        assert_eq!(check.2.unwrap().content, changed);
        let response = output(&mut plugin, &check.0, 0, "", "");
        let write = writes(&response).remove(0);
        assert_eq!(
            (write.2.as_str(), write.3.as_deref()),
            (&*changed, Some("v1"))
        );
        let response = saved(&mut plugin, &write.0, "v2");
        let Some(Request::DockerCompose {
            id,
            action: ComposeAction::Up,
            options,
            live: true,
            ..
        }) = response.requests.first().cloned()
        else {
            panic!("{:?}", response.requests);
        };
        assert_eq!(options, [ComposeOption::Build]);
        plugin.handle(Event::DockerData {
            id: id.clone(),
            data: "Container web-1 Started\n".into(),
        });
        let shown = page(&mut plugin);
        assert!(shown.contains("up -d --build") && shown.contains("web-1 Started"));
        let response = output(&mut plugin, &id, 0, "", "");
        assert!(page(&mut plugin).contains("Réussi"));
        assert_eq!(composes(&response)[0].1, ComposeAction::Ls);
    }

    #[test]
    fn a_refused_file_is_neither_saved_nor_deployed() {
        let mut plugin = opened();
        write_in_editor(&mut plugin, "services:\n  web: [\n");
        let response = click(&mut plugin, "stack-deploy");
        let check = compose_id(&response);
        let response = output(
            &mut plugin,
            &check,
            15,
            "",
            "time=\"x\" level=warning msg=\"The \\\"A\\\" variable is not set.\"\nyaml: line 2: did not find expected node content",
        );
        assert!(response.requests.is_empty());
        let shown = page(&mut plugin);
        assert!(shown.contains("rien n’a été déployé"));
        assert!(shown.contains("Ligne 2") && shown.contains("Avertissement de Docker"));
        // Ligne du problème montrée dans l'éditeur ; la frappe retire l'avis dépassé.
        let go = button_like(&plugin.view(), "problem-go:").unwrap();
        click(&mut plugin, &go);
        assert_eq!(editor(&plugin.view()).unwrap().2, Some(2));
        write_in_editor(&mut plugin, COMPOSE);
        assert!(!page(&mut plugin).contains("Refusé par Docker"));
    }

    #[test]
    fn a_file_changed_on_the_server_is_never_overwritten_silently() {
        for keep in [true, false] {
            let mut plugin = opened();
            let mine = COMPOSE.replace("1.27", "1.28");
            let theirs = COMPOSE.replace("1.27", "1.29");
            write_in_editor(&mut plugin, &mine);
            let (id, ..) = editor(&plugin.view()).unwrap();
            let write = writes(&ui(&mut plugin, UiEvent::Submit { id })).remove(0);
            let response = plugin.handle(Event::StackConflict {
                id: write.0,
                file: String::new(),
            });
            let read = reads(&response).remove(0);
            file(&mut plugin, &read.0, Some(&theirs), "v9");
            let shown = page(&mut plugin);
            assert!(shown.contains("−     image: nginx:1.29"), "{shown}");
            assert!(shown.contains("+     image: nginx:1.28"));
            assert!(click(&mut plugin, "stack-deploy").requests.is_empty());
            if keep {
                let write = writes(&click(&mut plugin, "stack-keep-mine")).remove(0);
                assert_eq!(write.2, mine);
                assert_eq!(write.3.as_deref(), Some("v9"));
            } else {
                assert!(click(&mut plugin, "stack-take-theirs").requests.is_empty());
                assert_eq!(editor(&plugin.view()).unwrap().1, theirs);
                assert!(!plugin.stack_dirty());
            }
        }
    }

    #[test]
    fn only_the_different_lines_are_shown() {
        let old = "a\nb\nc\nd\ne\n";
        let new = "a\nB\nc\nd\nd2\ne\n";
        assert_eq!(
            difference(old, new, true),
            ["line 2", "− b", "+ B", "line 5", "+ d2"]
        );
        assert_eq!(difference("a\r\nb\r\n", "a\nb\n", true).len(), 1);
        // Énorme : borné, sans comparaison ligne à ligne.
        let many = |word: &str| {
            (0..3000)
                .map(|i| format!("{word}{i}\n"))
                .collect::<String>()
        };
        assert_eq!(difference(&many("a"), &many("b"), true).len(), MAX_DIFF + 1);
    }

    #[test]
    fn unsaved_changes_are_never_lost_without_asking() {
        let mut plugin = opened();
        write_in_editor(&mut plugin, "services: {}\n");
        // Relire la page ne touche pas au fichier modifié.
        assert_eq!(reads(&click(&mut plugin, "refresh")).len(), 1);
        select(&mut plugin, "host", "#5");
        assert_eq!(plugin.host, Some(4));
        click(&mut plugin, "stack-leave-no");
        click(&mut plugin, "stack-close");
        assert!(page(&mut plugin).contains("Quitter sans enregistrer"));
        // Autre geste : la question est retirée.
        click(&mut plugin, "stack-check");
        assert!(!page(&mut plugin).contains("Quitter sans enregistrer"));
        click(&mut plugin, "stack-close");
        assert_eq!(editor(&plugin.view()).unwrap().1, "services: {}\n");
        click(&mut plugin, "stack-leave-yes");
        assert!(plugin.stacks.open.is_none());
        let mut plugin = opened();
        write_in_editor(&mut plugin, "services: {}\n");
        select(&mut plugin, "host", "#5");
        click(&mut plugin, "stack-leave-yes");
        assert_eq!(plugin.host, Some(5));
    }

    #[test]
    fn the_mouse_buttons_ask_before_leaving_unsaved_changes() {
        let mut plugin = opened();
        write_in_editor(&mut plugin, "services: {}\n");
        for back in [true, true, false] {
            plugin.handle(Event::Navigate { back });
            let shown = page(&mut plugin);
            assert!(shown.contains("Quitter sans enregistrer"));
            assert_eq!(editor(&plugin.view()).unwrap().1, "services: {}\n");
        }
        click(&mut plugin, "stack-leave-yes");
        assert!(plugin.stacks.open.is_none());
        // « Suivant » relit la stack sur le serveur : l'abandon reste un abandon.
        let forward = plugin.handle(Event::Navigate { back: false });
        assert_eq!(plugin.stacks.open_name(), Some("web"));
        assert!(!reads(&forward).is_empty() && !plugin.stack_dirty());
        plugin.handle(Event::Navigate { back: true });
        assert!(plugin.stacks.open.is_none());
    }

    #[test]
    fn a_long_file_is_only_checked_by_docker() {
        let mut plugin = opened();
        let long = format!("{COMPOSE}{}", "# commentaire\n".repeat(3000));
        write_in_editor(&mut plugin, &long);
        let shown = page(&mut plugin);
        assert!(shown.contains("Fichier long") && !shown.contains("manquante"));
        let check = composes(&click(&mut plugin, "stack-check")).remove(0);
        assert_eq!(check.2.unwrap().content, long);
    }

    #[test]
    fn windows_line_endings_are_put_back() {
        let mut file = File::new("/a/compose.yml".into(), 1);
        file.load(Some("a: 1\r\nb: 2\r\n".into()), Some("v".into()));
        assert_eq!(file.text, "a: 1\nb: 2\n");
        assert!(!file.dirty());
        file.text.push_str("c: 3\n");
        assert_eq!(file.written(), "a: 1\r\nb: 2\r\nc: 3\r\n");
        // Mélange : laissé tel quel.
        file.load(Some("a: 1\r\nb: 2\n".into()), Some("w".into()));
        assert_eq!(file.written(), "a: 1\r\nb: 2\n");
    }

    #[test]
    fn failures_are_told_and_ask_nothing_more() {
        let mut plugin = opened();
        write_in_editor(&mut plugin, "services: {}\n");
        let write = writes(&click(&mut plugin, "stack-save")).remove(0);
        let response = end(
            &mut plugin,
            &write.0,
            "stack file: permission denied or missing folder",
        );
        assert!(response.requests.is_empty());
        assert!(page(&mut plugin).contains("Fichier refusé"));
        assert!(plugin.stack_dirty());
        // Commande coupée : dite comme un échec.
        let down = click(&mut plugin, "stack-down");
        assert!(down.requests.is_empty());
        let run = compose_id(&click(&mut plugin, "stack-down"));
        assert!(
            end(&mut plugin, &run, "connection lost")
                .requests
                .is_empty()
        );
        assert!(page(&mut plugin).contains("Échec : connection lost"));
    }

    #[test]
    fn without_the_file_permission_the_stack_is_still_driven() {
        let (mut plugin, _) = plugin(false);
        let response = ui(
            &mut plugin,
            UiEvent::Row {
                id: "stacks".into(),
                row: "web".into(),
            },
        );
        assert!(reads(&response).is_empty());
        assert!(page(&mut plugin).contains("compose et .env"));
        let up = composes(&click(&mut plugin, "stack-deploy"));
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].1, ComposeAction::Up);
    }
}
