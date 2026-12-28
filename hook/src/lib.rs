//! Récepteur de webhooks du plugin Docker : il tourne dans un petit conteneur sur le serveur,
//! vérifie les appels signés de GitHub (ou regarde le dépôt de temps en temps), puis redéploie
//! la stack. Le plugin l'installe et le règle en y lançant ses commandes ; rien d'autre ne
//! peut changer ses réglages.
//!
//! Son dossier doit avoir le même chemin sur le serveur et dans le conteneur : Docker cherche
//! sur le serveur les dossiers relatifs (`./config`) écrits dans les fichiers compose.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub mod deploy;
pub mod hooks;
pub mod keys;
pub mod runs;
pub mod server;
pub mod signature;

const IMAGE: &str = concat!(
    "ghcr.io/hermash-git/roselet-hook:",
    env!("CARGO_PKG_VERSION")
);

/// Où tout est rangé et quels programmes sont lancés.
#[derive(Debug, Clone)]
pub struct Settings {
    pub dir: PathBuf,
    pub docker: PathBuf,
    pub ssh: PathBuf,
    pub ssh_keygen: PathBuf,
    /// Cette image : elle contient aussi `docker compose`, pour les stacks sans dépôt.
    pub image: String,
    /// Protocoles permis à Git, séparés par `:`.
    pub protocols: String,
}

impl Settings {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            docker: "docker".into(),
            ssh: "ssh".into(),
            ssh_keygen: "ssh-keygen".into(),
            image: IMAGE.into(),
            protocols: "https:http:ssh".into(),
        }
    }

    /// Dossier du dépôt d'une stack.
    pub fn checkout(&self, project: &str) -> PathBuf {
        self.dir.join("stacks").join(project)
    }
}

/// Secondes depuis 1970.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Écrit un fichier en entier ou pas du tout, lisible par son propriétaire seulement.
pub fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let folder = path.parent().unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(folder)?;
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = folder.join(name);
    let _ = std::fs::remove_file(&temporary);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}
