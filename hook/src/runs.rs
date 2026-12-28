//! Déploiements demandés (`queue/`), faits (`runs/`) et webhooks reçus (`seen/`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::hooks::is_project;
use crate::{Settings, now, write_private};

/// Déploiements gardés par stack.
pub const MAX_RUNS: usize = 20;
/// Fin de la sortie gardée pour chacun.
pub const MAX_OUTPUT: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// Webhook reçu.
    Push,
    /// Bouton du plugin.
    Manual,
    /// Vérification régulière du dépôt.
    Check,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Running,
    Done,
    Failed,
    /// Le récepteur s'est arrêté pendant le déploiement.
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Git,
    /// Images d'une stack sans dépôt.
    Pull,
    Compose,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    /// Début, en secondes depuis 1970.
    pub at: u64,
    pub seconds: u64,
    pub by: Trigger,
    pub state: State,
    pub step: Step,
    /// Vide tant que le dépôt n'a pas été lu.
    pub commit: String,
    pub subject: String,
    pub output: String,
}

impl Run {
    pub fn new(by: Trigger) -> Self {
        Self {
            at: now(),
            seconds: 0,
            by,
            state: State::Running,
            step: Step::Git,
            commit: String::new(),
            subject: String::new(),
            output: String::new(),
        }
    }
}

fn file(settings: &Settings, folder: &str, project: &str) -> PathBuf {
    settings.dir.join(folder).join(project)
}

/// Demande un déploiement ; plusieurs demandes avant qu'il commence n'en font qu'un.
pub fn ask(settings: &Settings, project: &str, by: Trigger) -> std::io::Result<()> {
    let path = file(settings, "queue", project);
    // Un webhook ne remplace pas un « Déployer maintenant » déjà demandé.
    if by != Trigger::Manual && path.exists() {
        return Ok(());
    }
    let text = serde_json::to_vec(&by)?;
    write_private(&path, &text)
}

/// Prend la plus ancienne demande : elle ne revient pas si le récepteur s'arrête ensuite.
pub fn take(settings: &Settings) -> Option<(String, Trigger)> {
    let entries = std::fs::read_dir(settings.dir.join("queue")).ok()?;
    let (_, project) = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let at = e.metadata().ok()?.modified().ok()?;
            is_project(&name).then_some((at, name))
        })
        .min()?;
    let path = file(settings, "queue", &project);
    let by = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Trigger::Manual);
    std::fs::remove_file(&path).ok()?;
    Some((project, by))
}

pub fn is_waiting(settings: &Settings, project: &str) -> bool {
    file(settings, "queue", project).exists()
}

/// Déploiements faits, le plus récent d'abord.
pub fn load(settings: &Settings, project: &str) -> Vec<Run> {
    std::fs::read(file(settings, "runs", project))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Range ce déploiement : à la place du même déjà rangé, sinon en tête. Un dépôt ou un registre
/// injoignable à chaque vérification ne remplit pas la liste.
pub fn save(settings: &Settings, project: &str, run: &Run) {
    let mut runs = load(settings, project);
    let again = |old: &Run| {
        let unread =
            |r: &Run| r.by == Trigger::Check && r.state == State::Failed && r.step != Step::Compose;
        (old.at == run.at && old.by == run.by) || (unread(old) && unread(run))
    };
    match runs.first_mut() {
        Some(first) if again(first) => *first = run.clone(),
        _ => runs.insert(0, run.clone()),
    }
    runs.truncate(MAX_RUNS);
    let written = serde_json::to_vec(&runs)
        .map_err(std::io::Error::from)
        .and_then(|bytes| write_private(&file(settings, "runs", project), &bytes));
    if let Err(e) = written {
        eprintln!("{project}: the history could not be written: {e}");
    }
}

/// Au démarrage : un déploiement resté « en cours » ne l'est plus.
pub fn interrupt(settings: &Settings, project: &str) {
    let running = load(settings, project).into_iter().next();
    if let Some(mut run) = running.filter(|run| run.state == State::Running) {
        run.state = State::Interrupted;
        save(settings, project, &run);
    }
}

/// Heure du dernier webhook accepté : le plugin peut dire si l'adresse est joignable.
pub fn saw(settings: &Settings, project: &str) {
    let _ = write_private(
        &file(settings, "seen", project),
        now().to_string().as_bytes(),
    );
}

pub fn seen(settings: &Settings, project: &str) -> Option<u64> {
    let text = std::fs::read_to_string(file(settings, "seen", project)).ok()?;
    text.trim().parse().ok()
}

pub fn forget(settings: &Settings, project: &str) {
    for folder in ["queue", "runs", "seen"] {
        let _ = std::fs::remove_file(file(settings, folder, project));
    }
}
