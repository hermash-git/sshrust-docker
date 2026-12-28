//! Stacks reliées à un dépôt Git : `hooks.json`, lisible par root seulement.

use std::fs::File;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Settings, keys, write_private};

/// Stacks reliées au plus.
pub const MAX_HOOKS: usize = 50;
const MAX_FILES: usize = 8;
const MAX_ENV: usize = 60 * 1024;
/// Une semaine, en minutes.
const MAX_EVERY: u32 = 7 * 24 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    Project,
    Repo,
    Branch,
    File,
    Env,
    Every,
    TooMany,
    Unknown,
    /// Fichiers compose d'une stack sans dépôt absents du serveur.
    Missing(String),
    /// Réglages illisibles ou impossibles à écrire.
    Storage(String),
}

impl Problem {
    /// Nom stable, traduit par le plugin.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Repo => "repo",
            Self::Branch => "branch",
            Self::File => "file",
            Self::Env => "env",
            Self::Every => "every",
            Self::TooMany => "too_many",
            Self::Unknown => "unknown",
            Self::Missing(_) => "missing",
            Self::Storage(_) => "storage",
        }
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Project => "invalid stack name",
            Self::Repo => "the repository must be an https or ssh address without a password",
            Self::Branch => "invalid branch name",
            Self::File => "compose files are given by their path inside the repository",
            Self::Env => "the .env is too large or is not text",
            Self::Every => "the check is at most once a week (10080 minutes)",
            Self::TooMany => "too many stacks",
            Self::Unknown => "this stack is not linked to a repository",
            Self::Missing(e) => return write!(f, "compose files not found on the server: {e}"),
            Self::Storage(reason) => return write!(f, "settings: {reason}"),
        })
    }
}

impl std::error::Error for Problem {}

impl From<std::io::Error> for Problem {
    fn from(e: std::io::Error) -> Self {
        Self::Storage(e.to_string())
    }
}

/// Réglages demandés par le plugin.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wanted {
    pub project: String,
    /// Vide avec `images`.
    pub repo: String,
    pub branch: String,
    /// Fichiers compose dans le dépôt ; vide = celui que Compose trouve seul. Avec `images`,
    /// leurs chemins complets sur le serveur.
    #[serde(default)]
    pub files: Vec<String>,
    /// Minutes entre deux vérifications du dépôt ; 0 = webhook seulement.
    #[serde(default)]
    pub every: u32,
    #[serde(default)]
    pub build: bool,
    #[serde(default)]
    pub pull: bool,
    /// Stack sans dépôt : ses images sont téléchargées à nouveau, ses fichiers restent où ils
    /// sont.
    #[serde(default)]
    pub images: bool,
    /// Contenu du `.env` à poser à côté du fichier compose ; absent = ne pas y toucher.
    #[serde(default)]
    pub env: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hook {
    pub project: String,
    pub repo: String,
    pub branch: String,
    pub files: Vec<String>,
    pub every: u32,
    pub build: bool,
    pub pull: bool,
    #[serde(default)]
    pub images: bool,
    pub secret: String,
}

// Le secret ne doit jamais finir dans un journal.
impl std::fmt::Debug for Hook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hook")
            .field("project", &self.project)
            .field("repo", &self.repo)
            .field("branch", &self.branch)
            .finish_non_exhaustive()
    }
}

impl Hook {
    /// Même dépôt, à l'écriture près.
    pub fn same_repo(&self, other: &Self) -> bool {
        !self.images && !other.images && plain(&self.repo) == plain(&other.repo)
    }

    /// Dépôt lu par SSH, avec la clé de la stack.
    pub fn is_ssh(&self) -> bool {
        !self.images && ssh_parts(&self.repo).is_some()
    }

    /// `.env` lu par Compose : à côté du premier fichier.
    fn env_path(&self, checkout: &Path) -> PathBuf {
        let folder = self.files.first().map(Path::new).and_then(Path::parent);
        checkout.join(folder.unwrap_or(Path::new(""))).join(".env")
    }
}

/// Nom de projet de Compose.
pub fn is_project(name: &str) -> bool {
    name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Serveur et chemin d'une adresse SSH : `git@hôte:chemin` ou `ssh://git@hôte:22/chemin`.
fn ssh_parts(url: &str) -> Option<(&str, &str)> {
    let (place, path) = match url.strip_prefix("ssh://") {
        Some(rest) => rest.split_once('/')?,
        None if url.contains("://") => return None,
        None => url.split_once(':')?,
    };
    let (user, host) = place.split_once('@')?;
    // Ni l'un ni l'autre ne peut passer pour une option de `ssh`.
    let plain = |text: &str, more: &str| {
        text.starts_with(|c: char| c.is_ascii_alphanumeric())
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || more.contains(c))
    };
    let port = if url.starts_with("ssh://") { ":" } else { "" };
    (plain(user, "._-") && plain(host, &format!(".-{port}"))).then_some((host, path))
}

/// Le même dépôt s'écrit de plusieurs façons : `https://…`, `git@…:…`, `ssh://…`.
fn plain(repo: &str) -> String {
    let repo = match ssh_parts(repo) {
        Some((host, path)) => {
            let host = host.split_once(':').map_or(host, |(host, _)| host);
            format!("{host}/{}", path.trim_start_matches('/'))
        }
        None => repo
            .split_once("://")
            .map_or(repo, |(_, rest)| rest)
            .to_owned(),
    };
    let repo = repo.trim_end_matches('/');
    repo.strip_suffix(".git").unwrap_or(repo).to_lowercase()
}

fn is_repo(url: &str) -> bool {
    let safe = url.len() <= 500
        && url.bytes().all(|b| b.is_ascii_graphic())
        && !url.contains(['?', '#', '\\', '\'', '"']);
    if let Some((_, path)) = ssh_parts(url) {
        return safe && !path.is_empty() && !path.starts_with('-') && !path.contains('@');
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    matches!(scheme, "https" | "http")
        && safe
        && !host.is_empty()
        && !path.is_empty()
        // Pas de mot de passe dans l'adresse.
        && !url.contains('@')
}

/// Règles de `git check-ref-format`, en plus strict.
fn is_branch(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with(['-', '/'])
        && !name.ends_with(['/', '.'])
        && !name.contains("..")
        && !name.contains("//")
        && !name.contains("@{")
        && !name
            .split('/')
            .any(|part| part.starts_with('.') || part.ends_with(".lock"))
        && name
            .chars()
            .all(|c| !c.is_control() && !c.is_whitespace() && !"~^:?*[\\".contains(c))
}

fn is_file(path: &str) -> bool {
    path.len() <= 300
        && (path.ends_with(".yml") || path.ends_with(".yaml"))
        && !path.starts_with('-')
        && !path.chars().any(char::is_control)
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(name) if name != ".git"))
}

/// Fichier compose d'une stack sans dépôt : chemin complet sur le serveur, qui entre dans une
/// option `--mount` de Docker.
fn is_server_file(path: &str) -> bool {
    path.len() <= 300
        && (path.ends_with(".yml") || path.ends_with(".yaml"))
        && path.starts_with('/')
        && !path.contains([',', '"', '\\'])
        && !path.chars().any(char::is_control)
        && Path::new(path)
            .components()
            .skip(1)
            .all(|part| matches!(part, Component::Normal(_)))
        // Jamais la racine du serveur.
        && Path::new(path).parent().is_some_and(|p| p != Path::new("/"))
}

fn new_secret() -> Result<String, Problem> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| Problem::Storage(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn path(settings: &Settings) -> PathBuf {
    settings.dir.join("hooks.json")
}

pub fn load(settings: &Settings) -> Result<Vec<Hook>, Problem> {
    match std::fs::read(path(settings)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| Problem::Storage(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

/// Relit, change et réécrit la liste sans qu'une autre commande passe entre-temps.
fn change<T>(
    settings: &Settings,
    edit: impl FnOnce(&mut Vec<Hook>) -> Result<T, Problem>,
) -> Result<T, Problem> {
    std::fs::create_dir_all(&settings.dir)?;
    let lock = File::create(settings.dir.join(".lock"))?;
    lock.lock()?;
    let mut hooks = load(settings)?;
    let result = edit(&mut hooks)?;
    let bytes = serde_json::to_vec_pretty(&hooks).map_err(|e| Problem::Storage(e.to_string()))?;
    write_private(&path(settings), &bytes)?;
    Ok(result)
}

pub fn check(wanted: &Wanted) -> Result<(), Problem> {
    let images = wanted.images;
    let checks = [
        (is_project(&wanted.project), Problem::Project),
        (images || is_repo(&wanted.repo), Problem::Repo),
        (images || is_branch(&wanted.branch), Problem::Branch),
        (
            wanted.files.len() <= MAX_FILES
                && if images {
                    !wanted.files.is_empty() && wanted.files.iter().all(|f| is_server_file(f))
                } else {
                    wanted.files.iter().all(|f| is_file(f))
                },
            Problem::File,
        ),
        (wanted.every <= MAX_EVERY, Problem::Every),
        (
            wanted
                .env
                .as_ref()
                .is_none_or(|env| env.len() <= MAX_ENV && !env.contains('\0')),
            Problem::Env,
        ),
    ];
    match checks.into_iter().find(|(good, _)| !good) {
        Some((_, problem)) => Err(problem),
        None => Ok(()),
    }
}

/// Relie une stack, ou change ses réglages. Rend le secret seulement quand il vient d'être
/// créé : il n'est plus montré ensuite.
pub fn set(settings: &Settings, wanted: Wanted) -> Result<Option<String>, Problem> {
    check(&wanted)?;
    let images = wanted.images;
    // Les fichiers d'une stack sans dépôt ne sont jamais touchés, son `.env` non plus.
    let env = wanted.env.clone().filter(|_| !images);
    let (hook, secret) = change(settings, |hooks| {
        let old = hooks.iter().position(|h| h.project == wanted.project);
        let known = old.map(|i| hooks[i].secret.clone());
        let secret = match &known {
            Some(secret) => secret.clone(),
            None if hooks.len() >= MAX_HOOKS => return Err(Problem::TooMany),
            None => new_secret()?,
        };
        let hook = Hook {
            project: wanted.project,
            repo: if images { String::new() } else { wanted.repo },
            branch: if images { String::new() } else { wanted.branch },
            files: wanted.files,
            every: wanted.every,
            build: wanted.build,
            pull: wanted.pull,
            images,
            secret: secret.clone(),
        };
        match old {
            Some(i) => hooks[i] = hook.clone(),
            None => hooks.push(hook.clone()),
        }
        Ok((hook, known.is_none().then_some(secret)))
    })?;
    if hook.is_ssh() {
        keys::make(settings, &hook.project)?;
    } else {
        keys::forget(settings, &hook.project);
    }
    if let Some(env) = env {
        let target = hook.env_path(&settings.checkout(&hook.project));
        write_private(&target, env.as_bytes())?;
    }
    Ok(secret)
}

/// Nouveau secret : l'ancien ne marche plus.
pub fn renew(settings: &Settings, project: &str) -> Result<String, Problem> {
    let secret = new_secret()?;
    change(settings, |hooks| {
        let hook = hooks.iter_mut().find(|h| h.project == project);
        hook.ok_or(Problem::Unknown)?.secret.clone_from(&secret);
        Ok(())
    })?;
    Ok(secret)
}

/// Oublie le lien. La stack continue de tourner et ses fichiers restent.
pub fn remove(settings: &Settings, project: &str) -> Result<(), Problem> {
    change(settings, |hooks| {
        let before = hooks.len();
        hooks.retain(|h| h.project != project);
        if hooks.len() == before {
            return Err(Problem::Unknown);
        }
        Ok(())
    })?;
    crate::runs::forget(settings, project);
    keys::forget(settings, project);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_could_escape_are_refused() {
        for good in ["web", "my-app_2", "0ad"] {
            assert!(is_project(good), "{good}");
        }
        for bad in ["", "-x", "Web", "a/b", "..", "a b", &"x".repeat(64)] {
            assert!(!is_project(bad), "{bad}");
        }
        for good in [
            "https://github.com/a/b",
            "http://gitea.lan:3000/a/b.git",
            "git@github.com:a/b.git",
            "ssh://git@gitlab.lan:2222/groupe/sous-groupe/b.git",
        ] {
            assert!(is_repo(good), "{good}");
        }
        for bad in [
            "",
            "--upload-pack=x",
            "ext::sh -c id",
            "file:///etc",
            "ssh://-oProxyCommand=id@host/a",
            "ssh://git@-oProxyCommand=id/a",
            "git@-x:a",
            "-x@host:a",
            "git@host:",
            "git@host:-x",
            "host:a/b",
            "git@host:a b",
            "git:pass@host:a",
            "https://user:pass@host/a",
            "https://host",
            "https://host/",
            "https://host/a b",
            "https://host/a?token=x",
        ] {
            assert!(!is_repo(bad), "{bad}");
        }
        for good in ["main", "release/1.2", "été"] {
            assert!(is_branch(good), "{good}");
        }
        for bad in [
            "", "-f", "a..b", "a b", "a:b", "/a", "a/", "a/.b", "x.lock", "a\nb",
        ] {
            assert!(!is_branch(bad), "{bad}");
        }
        for good in ["compose.yaml", "apps/web/docker-compose.yml"] {
            assert!(is_file(good), "{good}");
        }
        for bad in [
            "/etc/x.yml",
            "../x.yml",
            "a/../../x.yml",
            "-f.yml",
            "x.env",
            ".git/x.yml",
            "",
        ] {
            assert!(!is_file(bad), "{bad}");
        }
        for good in ["/srv/web/compose.yml", "/opt/a b/docker-compose.yaml"] {
            assert!(is_server_file(good), "{good}");
        }
        for bad in [
            "compose.yml",
            "/compose.yml",
            "/srv/../etc/x.yml",
            "/srv/a,dst=/etc/x.yml",
            "/srv/web/.env",
        ] {
            assert!(!is_server_file(bad), "{bad}");
        }
    }

    #[test]
    fn the_same_repository_is_known_under_its_spellings() {
        let hook = |repo: &str| Hook {
            project: "p".into(),
            repo: repo.into(),
            branch: "main".into(),
            files: Vec::new(),
            every: 0,
            build: false,
            pull: false,
            images: false,
            secret: "motdepasse".into(),
        };
        let a = hook("https://github.com/Moi/App.git");
        assert!(a.same_repo(&hook("https://github.com/moi/app/")));
        assert!(a.same_repo(&hook("git@github.com:moi/app.git")));
        assert!(a.same_repo(&hook("ssh://git@github.com:22/moi/app")));
        assert!(!a.same_repo(&hook("https://github.com/moi/app2")));
        assert!(!a.is_ssh() && hook("git@github.com:moi/app.git").is_ssh());
        assert!(!format!("{a:?}").contains("motdepasse"));
    }
}
