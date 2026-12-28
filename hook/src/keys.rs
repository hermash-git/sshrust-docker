//! Clé SSH d'une stack, pour lire un dépôt privé. Le récepteur la crée et garde la partie
//! privée ; l'utilisateur ajoute la partie publique à son dépôt, en lecture seule. Aucun mot de
//! passe ni jeton de son compte n'arrive donc sur le serveur.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::Settings;
use crate::hooks::Problem;

fn path(settings: &Settings, project: &str) -> PathBuf {
    settings.dir.join("keys").join(project)
}

/// Partie publique, si la clé existe.
pub fn public(settings: &Settings, project: &str) -> Option<String> {
    let text = std::fs::read_to_string(path(settings, project).with_extension("pub")).ok()?;
    Some(text.trim().to_owned())
}

fn only_owner(path: &Path, mode: u32) -> std::io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// Partie publique ; la clé est créée si besoin.
pub fn make(settings: &Settings, project: &str) -> Result<String, Problem> {
    let folder = settings.dir.join("keys");
    let path = path(settings, project);
    std::fs::create_dir_all(&folder)?;
    // Avant la clé : selon sa version, `ssh-keygen` la crée lisible par tous, et `ssh` la refuse.
    only_owner(&folder, 0o700)?;
    if let Some(key) = public(settings, project) {
        return Ok(key);
    }
    // Reste d'une création interrompue : `ssh-keygen` demanderait s'il faut l'écraser.
    let _ = std::fs::remove_file(&path);
    let made = Command::new(&settings.ssh_keygen)
        .args(["-q", "-t", "ed25519", "-N", "", "-C"])
        .arg(format!("roselet-hook {project}"))
        .arg("-f")
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Problem::Storage(format!("ssh-keygen: {e}")))?;
    if made.status.success() {
        only_owner(&path, 0o600)?;
    }
    public(settings, project)
        .filter(|_| made.status.success())
        .ok_or_else(|| {
            let said = String::from_utf8_lossy(&made.stderr);
            Problem::Storage(format!("ssh-keygen: {}", said.trim()))
        })
}

pub fn forget(settings: &Settings, project: &str) {
    let path = path(settings, project);
    let _ = std::fs::remove_file(path.with_extension("pub"));
    let _ = std::fs::remove_file(path);
}

/// Mot pour `sh`, qui lit `GIT_SSH_COMMAND`.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Commande SSH donnée à Git : cette clé seulement, jamais de question. Le serveur est retenu à
/// la première connexion ; s'il change ensuite, la lecture échoue.
pub fn ssh_command(settings: &Settings, project: &str) -> String {
    let known = settings.dir.join("known_hosts");
    let word = |path: &Path| quoted(&path.to_string_lossy());
    [
        word(&settings.ssh),
        "-F /dev/null -o BatchMode=yes -o IdentitiesOnly=yes -o ConnectTimeout=20".into(),
        "-o StrictHostKeyChecking=accept-new -o".into(),
        quoted(&format!("UserKnownHostsFile=\"{}\"", known.display())),
        "-i".into(),
        word(&path(settings, project)),
    ]
    .join(" ")
}
