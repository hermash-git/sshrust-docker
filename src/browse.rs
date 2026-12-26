//! Parcourir un volume. L'API de Docker ne sait pas lister un volume : un petit conteneur
//! temporaire le monte en lecture seule, et deux commandes fixes y lisent un dossier ou le
//! début d'un fichier. Il n'a ni réseau ni droit d'écrire, et disparaît à la fermeture, ou
//! tout seul après dix minutes si SSHRUST est coupé.

use serde_json::{Value, json};
use sshrust_plugin_sdk::api::{ButtonStyle, Icon, Request, TextStyle, Tone, UiEvent, View};
use sshrust_plugin_sdk::view::{muted, row, text};

use crate::history::day;
use crate::pull::Pull;
use crate::resources::{MAX_ROWS, encode, grid, mono};
use crate::{DockerPlugin, action, caption, daemon_message, is_safe_name, size};

pub(crate) const LABEL: &str = "sshrust.browse";
const IMAGE: &str = "busybox:latest";
const LIFETIME: &str = "600";
/// Entrées lues au plus dans un dossier, octets et lignes au plus d'un fichier.
const MAX_ENTRIES: usize = 1000;
const MAX_FILE: usize = 32 * 1024;
const MAX_LINES: usize = 1500;

/// `$1` = dossier. Un argument, jamais collé dans la commande. La première ligne dit que le
/// dossier a pu être ouvert ; sans elle, la réponse est un message d'erreur.
const LIST: &str = "cd \"$1\" && echo =ok && find . -mindepth 1 -maxdepth 1 -exec stat -c '%f %s %Y %n' {} + 2>/dev/null | head -n 1001 | head -c 400000";
/// Un lien n'est pas suivi, et un tube bloquerait la lecture.
const READ: &str =
    "[ -f \"$1\" ] && [ ! -L \"$1\" ] && [ -r \"$1\" ] && echo =ok && head -c 32768 \"$1\"";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Volume,
    Images,
    NoImage,
    Pull,
    Create,
    Start,
    Exec,
    Run,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Goal {
    /// Dossier à lire (segments depuis la racine du volume).
    List(Vec<String>),
    /// Fichier du dossier affiché.
    Read(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Folder,
    File,
    Link,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    name: String,
    kind: Kind,
    size: u64,
    time: i64,
}

#[derive(Debug)]
struct Opened {
    name: String,
    lines: Vec<String>,
    note: Option<&'static str>,
}

#[derive(Debug)]
pub(crate) struct Browse {
    volume: String,
    host: u64,
    step: Step,
    /// Demande dont la réponse est attendue.
    waiting: String,
    image: String,
    /// Conteneur temporaire, vide tant qu'il n'existe pas.
    helper: String,
    goal: Goal,
    path: Vec<String>,
    entries: Vec<Entry>,
    file: Option<Opened>,
    error: Option<String>,
    pull: Option<Pull>,
    /// Le conteneur avait expiré et a déjà été recréé pour cette demande.
    retried: bool,
}

impl Browse {
    fn is_busy(&self) -> bool {
        !matches!(self.step, Step::Ready | Step::NoImage) && self.error.is_none()
    }
}

/// Nom de fichier utilisable : ni séparateur, ni contrôle, ni octet illisible.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|c| c == '/' || c == '\u{fffd}' || c.is_control())
}

/// Contenu après la ligne `=ok` ; `Err` = ce que la commande a dit.
fn answer(body: &str) -> Result<&str, String> {
    match body.split_once('\n') {
        Some((first, rest)) if first.trim_end() == "=ok" => Ok(rest),
        _ if body.trim_end() == "=ok" => Ok(""),
        _ => Err(body.trim().chars().take(300).collect()),
    }
}

/// Lignes de [`LIST`] : mode en hexadécimal, taille, date, nom. Une ligne illisible (nom avec
/// un saut de ligne) est ignorée.
fn entries(body: &str) -> Vec<Entry> {
    let mut found: Vec<Entry> = body
        .lines()
        .filter_map(|line| {
            let mut parts = line.trim_end_matches('\r').splitn(4, ' ');
            let mode = u32::from_str_radix(parts.next()?, 16).ok()?;
            let size = parts.next()?.parse().ok()?;
            let time = parts.next()?.parse().ok()?;
            let name = parts.next()?.strip_prefix("./")?;
            let kind = match mode & 0xf000 {
                _ if !is_plain_name(name) => Kind::Other,
                0x4000 => Kind::Folder,
                0x8000 => Kind::File,
                0xa000 => Kind::Link,
                _ => Kind::Other,
            };
            Some(Entry {
                name: name.to_owned(),
                kind,
                size,
                time,
            })
        })
        .collect();
    found.sort_by(|a, b| {
        (a.kind != Kind::Folder, a.name.to_lowercase())
            .cmp(&(b.kind != Kind::Folder, b.name.to_lowercase()))
    });
    found
}

/// Début d'un fichier texte ; un contenu binaire n'est pas affiché.
fn opened(name: &str, body: &str, english: bool) -> Opened {
    let tr = |fr: &'static str, en: &'static str| if english { en } else { fr };
    let unreadable = body.chars().filter(|c| *c == '\u{fffd}').count();
    if body.contains('\0') || unreadable * 20 > body.chars().count() {
        return Opened {
            name: name.to_owned(),
            lines: Vec::new(),
            note: Some(tr(
                "Fichier binaire : il ne s'affiche pas.",
                "Binary file: it cannot be shown.",
            )),
        };
    }
    let mut lines: Vec<String> = body
        .lines()
        .map(|line| {
            line.trim_end_matches('\r')
                .chars()
                .map(|c| if c.is_control() && c != '\t' { '·' } else { c })
                .collect()
        })
        .collect();
    let cut = lines.len() > MAX_LINES || body.len() >= MAX_FILE;
    lines.truncate(MAX_LINES);
    Opened {
        name: name.to_owned(),
        note: if lines.is_empty() {
            Some(tr("Fichier vide.", "Empty file."))
        } else if cut {
            Some(tr(
                "Seul le début du fichier est affiché.",
                "Only the start of the file is shown.",
            ))
        } else {
            None
        },
        lines,
    }
}

/// Le conteneur temporaire : il ne peut que lire le volume.
fn helper(volume: &str, image: &str) -> Value {
    json!({
        "Image": image,
        "Entrypoint": ["sleep", LIFETIME],
        "Cmd": [],
        "User": "0",
        "NetworkDisabled": true,
        "Labels": { LABEL: volume },
        "HostConfig": {
            "Mounts": [{
                "Type": "volume", "Source": volume, "Target": "/volume", "ReadOnly": true,
                "VolumeOptions": {"NoCopy": true},
            }],
            "NetworkMode": "none",
            "AutoRemove": true,
            "ReadonlyRootfs": true,
            "CapDrop": ["ALL"],
            // Lire les fichiers d'un autre utilisateur, sans pouvoir y écrire.
            "CapAdd": ["DAC_READ_SEARCH"],
            "SecurityOpt": ["no-new-privileges"],
            "PidsLimit": 32,
        },
    })
}

impl DockerPlugin {
    pub(crate) fn browse_volume(&mut self, volume: &str) -> Vec<Request> {
        let Some(host) = self.host.filter(|_| self.volume(volume).is_some()) else {
            return Vec::new();
        };
        let mut requests = self.close_browse();
        self.browse = Some(Browse {
            volume: volume.to_owned(),
            host,
            step: Step::Volume,
            waiting: String::new(),
            image: String::new(),
            helper: String::new(),
            goal: Goal::List(Vec::new()),
            path: Vec::new(),
            entries: Vec::new(),
            file: None,
            error: None,
            pull: None,
            retried: false,
        });
        requests.extend(self.browse_step(Step::Volume));
        requests
    }

    /// Ferme la vue et supprime le conteneur temporaire.
    pub(crate) fn close_browse(&mut self) -> Vec<Request> {
        let Some(mut browse) = self.browse.take() else {
            return Vec::new();
        };
        if let Some(pull) = &mut browse.pull {
            return vec![pull.cancel()];
        }
        if browse.step == Step::Create && browse.error.is_none() {
            // Créé peut-être déjà : il sera supprimé dès que Docker aura donné son nom.
            self.browse_orphans.insert(browse.waiting, browse.host);
            return Vec::new();
        }
        self.drop_helper(browse.host, &browse.helper)
    }

    /// Sans `v=1` : aucun volume ne part avec lui.
    fn drop_helper(&mut self, host: u64, helper: &str) -> Vec<Request> {
        if helper.is_empty() {
            return Vec::new();
        }
        vec![Request::Docker {
            id: self.next_id("browse-end"),
            host,
            method: "DELETE".into(),
            path: format!("/containers/{helper}?force=1"),
            body: None,
        }]
    }

    fn browse_step(&mut self, step: Step) -> Vec<Request> {
        let id = self.next_id("browse");
        let Some(browse) = &mut self.browse else {
            return Vec::new();
        };
        browse.step = step;
        browse.waiting = id.clone();
        browse.error = None;
        let mut body = None;
        let (method, path) = match step {
            // Monter un volume disparu le recréerait, vide.
            Step::Volume => ("GET", format!("/volumes/{}", browse.volume)),
            Step::Images => {
                let filters = r#"{"reference":["busybox","alpine"]}"#;
                ("GET", format!("/images/json?filters={}", encode(filters)))
            }
            Step::Pull => {
                let pull = Pull::new(IMAGE, browse.host, id);
                let request = pull.request();
                browse.pull = Some(pull);
                return vec![request];
            }
            Step::Create => {
                body = Some(helper(&browse.volume, &browse.image).to_string());
                ("POST", "/containers/create".to_owned())
            }
            Step::Start => ("POST", format!("/containers/{}/start", browse.helper)),
            Step::Exec => {
                let (script, target) = match &browse.goal {
                    Goal::List(path) => (LIST, full_path(path, None)),
                    Goal::Read(name) => (READ, full_path(&browse.path, Some(name))),
                };
                body = Some(
                    json!({"AttachStdout": true, "AttachStderr": true, "Tty": true,
                        "Cmd": ["sh", "-c", script, "sh", target]})
                    .to_string(),
                );
                ("POST", format!("/containers/{}/exec", browse.helper))
            }
            Step::Run | Step::NoImage | Step::Ready => return Vec::new(),
        };
        vec![Request::Docker {
            id,
            host: browse.host,
            method: method.into(),
            path,
            body,
        }]
    }

    /// Réponse à l'étape en cours ; `None` = pas pour cette vue.
    pub(crate) fn browse_reply(
        &mut self,
        id: &str,
        reply: Result<(u16, &str), &str>,
    ) -> Option<Vec<Request>> {
        if let Some(host) = self.browse_orphans.remove(id) {
            let json: Value = match reply {
                Ok((_, body)) => serde_json::from_str(body).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            };
            let helper = json["Id"].as_str().filter(|id| is_safe_name(id));
            return Some(helper.map_or_else(Vec::new, |h| self.drop_helper(host, h)));
        }
        let english = self.english;
        let browse = self.browse.as_mut().filter(|b| b.waiting == id)?;
        browse.waiting.clear();
        let (code, body) = match reply {
            Ok(reply) => reply,
            Err(reason) => {
                browse.error = Some(reason.to_owned());
                return Some(Vec::new());
            }
        };
        if !(200..300).contains(&code) && code != 304 {
            // Dix minutes ont passé : le conteneur temporaire s'est arrêté, il en faut un autre.
            if browse.step == Step::Exec && matches!(code, 404 | 409) && !browse.retried {
                browse.retried = true;
                browse.helper.clear();
                return Some(self.browse_step(Step::Create));
            }
            browse.error = Some(format!("HTTP {code} : {}", daemon_message(body)));
            return Some(Vec::new());
        }
        let json: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let new_id = json["Id"].as_str().filter(|id| is_safe_name(id));
        let next = match browse.step {
            Step::Volume => Step::Images,
            Step::Images => {
                let tag = json
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|i| i["RepoTags"].as_array().into_iter().flatten())
                    .filter_map(Value::as_str)
                    .find(|t| {
                        is_safe_name(t) && (t.starts_with("busybox:") || t.starts_with("alpine:"))
                    });
                match tag {
                    Some(tag) => {
                        browse.image = tag.to_owned();
                        Step::Create
                    }
                    None => {
                        browse.step = Step::NoImage;
                        return Some(Vec::new());
                    }
                }
            }
            Step::Create => match new_id {
                Some(id) => {
                    browse.helper = id.to_owned();
                    Step::Start
                }
                None => {
                    browse.error = Some("?".into());
                    return Some(Vec::new());
                }
            },
            Step::Start => Step::Exec,
            Step::Exec => {
                let Some(exec) = new_id.map(str::to_owned) else {
                    browse.error = Some("?".into());
                    return Some(Vec::new());
                };
                return Some(self.browse_run(&exec));
            }
            Step::Run => {
                browse.retried = false;
                browse.step = Step::Ready;
                match (answer(body), browse.goal.clone()) {
                    (Err(reason), _) => {
                        browse.error = Some(if reason.is_empty() {
                            if english {
                                "It cannot be read.".into()
                            } else {
                                "Lecture impossible.".into()
                            }
                        } else {
                            reason
                        });
                    }
                    (Ok(body), Goal::List(path)) => {
                        browse.path = path;
                        browse.file = None;
                        browse.entries = entries(body);
                    }
                    (Ok(body), Goal::Read(name)) => {
                        browse.file = Some(opened(&name, body, english));
                    }
                }
                return Some(Vec::new());
            }
            Step::Pull | Step::NoImage | Step::Ready => return Some(Vec::new()),
        };
        Some(self.browse_step(next))
    }

    fn browse_run(&mut self, exec: &str) -> Vec<Request> {
        let id = self.next_id("browse");
        let Some(browse) = &mut self.browse else {
            return Vec::new();
        };
        browse.step = Step::Run;
        browse.waiting = id.clone();
        vec![Request::Docker {
            id,
            host: browse.host,
            method: "POST".into(),
            path: format!("/exec/{exec}/start"),
            // Un terminal : sinon les sorties arriveraient mêlées à des en-têtes binaires.
            body: Some(json!({"Detach": false, "Tty": true}).to_string()),
        }]
    }

    /// Avancement du téléchargement de la petite image.
    pub(crate) fn browse_pull(&mut self, id: &str, data: &str) -> bool {
        let pull = self.browse.as_mut().and_then(|b| b.pull.as_mut());
        match pull.filter(|p| p.id == id) {
            Some(pull) => {
                pull.feed(data);
                true
            }
            None => false,
        }
    }

    pub(crate) fn browse_pull_ended(
        &mut self,
        id: &str,
        error: Option<&str>,
    ) -> Option<Vec<Request>> {
        let english = self.english;
        let browse = self.browse.as_mut()?;
        browse.pull.as_ref().filter(|p| p.id == id)?;
        let mut pull = browse.pull.take()?;
        match pull.end(error, english) {
            Ok(()) => {
                browse.image = IMAGE.into();
                Some(self.browse_step(Step::Create))
            }
            Err(reason) => {
                browse.step = Step::NoImage;
                browse.error = Some(reason);
                Some(Vec::new())
            }
        }
    }

    pub(crate) fn browse_ui(&mut self, event: &UiEvent) -> Option<Vec<Request>> {
        let browse = self.browse.as_mut()?;
        match event {
            UiEvent::Row { id, row } if id == "browse-files" => {
                if browse.is_busy() {
                    return Some(Vec::new());
                }
                let entry = row
                    .parse()
                    .ok()
                    .and_then(|i: usize| browse.entries.get(i))?;
                browse.goal = match entry.kind {
                    Kind::Folder => {
                        let mut path = browse.path.clone();
                        path.push(entry.name.clone());
                        Goal::List(path)
                    }
                    Kind::File => Goal::Read(entry.name.clone()),
                    Kind::Link | Kind::Other => return Some(Vec::new()),
                };
                Some(self.browse_step(Step::Exec))
            }
            UiEvent::Click { id } => match id.as_str() {
                "browse-close" => {
                    let mut requests = self.close_browse();
                    requests.extend(self.refresh());
                    Some(requests)
                }
                "browse-file-close" => {
                    browse.file = None;
                    Some(Vec::new())
                }
                "browse-pull" if browse.step == Step::NoImage => Some(self.browse_step(Step::Pull)),
                "browse-pull-cancel" => {
                    Some(browse.pull.as_mut().map(Pull::cancel).into_iter().collect())
                }
                id => {
                    let depth: usize = id.strip_prefix("browse-to:")?.parse().ok()?;
                    if browse.is_busy() || browse.helper.is_empty() {
                        return Some(Vec::new());
                    }
                    let mut path = browse.path.clone();
                    path.truncate(depth);
                    browse.goal = Goal::List(path);
                    Some(self.browse_step(Step::Exec))
                }
            },
            _ => None,
        }
    }

    pub(crate) fn browse_view(&self) -> Option<Vec<View>> {
        let browse = self.browse.as_ref()?;
        let mut out = vec![View::Bar {
            start: vec![
                action(
                    "browse-close",
                    Icon::Back,
                    self.tr("Fermer", "Close"),
                    ButtonStyle::Ghost,
                    false,
                ),
                text(browse.volume.clone(), TextStyle::Strong),
                View::Badge {
                    text: self.tr("lecture seule", "read only").into(),
                    tone: Tone::Info,
                },
            ],
            end: Vec::new(),
        }];
        if let Some(pull) = &browse.pull {
            out.push(pull.view(self.english, "browse-pull-cancel"));
        }
        if let Some(error) = &browse.error {
            out.push(text(error.clone(), TextStyle::Error));
        }
        match browse.step {
            Step::NoImage => {
                out.push(View::Notice {
                    tone: Tone::Info,
                    children: vec![
                        text(
                            self.tr(
                                "Il faut une petite image pour lire un volume.",
                                "A small image is needed to read a volume.",
                            ),
                            TextStyle::Strong,
                        ),
                        muted(self.tr(
                            "SSHRUST lance un conteneur temporaire, sans réseau, qui ne peut que lire ce volume. Ni busybox ni alpine n'est sur ce serveur : télécharger busybox (quelques Mo) ?",
                            "SSHRUST starts a temporary container, without network, that can only read this volume. Neither busybox nor alpine is on this server: download busybox (a few MB)?",
                        )),
                        row(vec![action(
                            "browse-pull",
                            Icon::Download,
                            self.tr("Télécharger busybox", "Download busybox"),
                            ButtonStyle::Primary,
                            false,
                        )]),
                    ],
                });
                return Some(out);
            }
            Step::Pull => return Some(out),
            _ => {}
        }
        if browse.helper.is_empty() && browse.is_busy() {
            out.push(muted(self.tr(
                "Préparation du conteneur temporaire…",
                "Preparing the temporary container…",
            )));
            return Some(out);
        }
        let mut crumbs = vec![action(
            "browse-to:0",
            Icon::Disk,
            &browse.volume,
            ButtonStyle::Ghost,
            false,
        )];
        for (i, part) in browse.path.iter().enumerate() {
            crumbs.push(action(
                format!("browse-to:{}", i + 1),
                Icon::ChevronRight,
                part,
                ButtonStyle::Ghost,
                false,
            ));
        }
        if browse.is_busy() {
            crumbs.push(muted(self.tr("Lecture…", "Reading…")));
        }
        out.push(View::Wrap { children: crumbs });
        if let Some(file) = &browse.file {
            out.push(self.opened_view(file));
        }
        if browse.entries.is_empty() {
            if !browse.is_busy() && browse.error.is_none() {
                out.push(muted(self.tr("Dossier vide.", "Empty folder.")));
            }
        } else {
            out.extend(self.entries_view(&browse.entries));
        }
        out.push(caption(self.tr(
            "Lu par un conteneur temporaire, supprimé à la fermeture (ou tout seul après dix minutes).",
            "Read through a temporary container, removed when you close (or by itself after ten minutes).",
        )));
        Some(out)
    }

    fn opened_view(&self, file: &Opened) -> View {
        let mut children = vec![View::Bar {
            start: vec![text(file.name.clone(), TextStyle::Strong)],
            end: vec![action(
                "browse-file-close",
                Icon::Close,
                self.tr("Fermer le fichier", "Close the file"),
                ButtonStyle::Ghost,
                true,
            )],
        }];
        if let Some(note) = file.note {
            children.push(caption(note));
        }
        if !file.lines.is_empty() {
            children.push(View::Log {
                lines: file.lines.clone(),
            });
        }
        View::Card { children }
    }

    fn entries_view(&self, entries: &[Entry]) -> Vec<View> {
        let rows: Vec<(String, Vec<View>)> = entries
            .iter()
            .take(MAX_ROWS * 2)
            .enumerate()
            .map(|(i, entry)| {
                let (kind, style) = match entry.kind {
                    Kind::Folder => (self.tr("dossier", "folder"), TextStyle::Strong),
                    Kind::File => (self.tr("fichier", "file"), TextStyle::Body),
                    Kind::Link => (
                        self.tr("lien (non suivi)", "link (not followed)"),
                        TextStyle::Muted,
                    ),
                    Kind::Other => (self.tr("spécial", "special"), TextStyle::Muted),
                };
                let shown: String = entry
                    .name
                    .chars()
                    .map(|c| if c.is_control() { '·' } else { c })
                    .collect();
                (
                    i.to_string(),
                    vec![
                        text(shown, style),
                        caption(kind),
                        mono(match entry.kind {
                            Kind::File => size(entry.size),
                            _ => "—".into(),
                        }),
                        caption(day(entry.time, self.english)),
                    ],
                )
            })
            .collect();
        let shown = rows.len();
        let columns = [
            (self.tr("Nom", "Name"), 5),
            (self.tr("Type", "Kind"), 2),
            (self.tr("Taille", "Size"), 2),
            (self.tr("Modifié", "Modified"), 2),
        ];
        let mut out = vec![grid("browse-files", &columns, rows)];
        if entries.len() > shown {
            let total = if entries.len() > MAX_ENTRIES {
                format!("{MAX_ENTRIES}+")
            } else {
                entries.len().to_string()
            };
            out.push(caption(if self.english {
                format!("{shown} of {total} entries shown.")
            } else {
                format!("{shown} entrées affichées sur {total}.")
            }));
        }
        out
    }
}

fn full_path(path: &[String], name: Option<&String>) -> String {
    let mut full = String::from("/volume");
    for part in path.iter().chain(name) {
        full.push('/');
        full.push_str(part);
    }
    full
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::containers::tests::{calls, click, page, reply, ui};
    use crate::volumes::tests::tab;
    use sshrust_plugin_sdk::Plugin;
    use sshrust_plugin_sdk::api::{Event, Response};

    const FOLDER: &str = "=ok\r\n81a4 12 1766000000 ./notes.txt\r\n41ed 4096 1766000000 ./sub dir\r\na1ff 5 1766000000 ./link\r\nn'importe quoi\r\n";

    fn body(response: &Response) -> Value {
        response
            .requests
            .iter()
            .find_map(|r| match r {
                Request::Docker {
                    body: Some(body), ..
                } => serde_json::from_str(body).ok(),
                _ => None,
            })
            .expect("corps")
    }

    fn answer_to(plugin: &mut DockerPlugin, from: &Response, path: &str, body: &str) -> Response {
        let call = calls(from)[0].clone();
        assert_eq!(call.1, path);
        reply(plugin, &call.0, 200, body)
    }

    /// Volume « nas » ouvert, son dossier racine lu.
    fn open() -> DockerPlugin {
        let mut plugin = tab();
        let start = click(&mut plugin, "browse:nas");
        let next = answer_to(&mut plugin, &start, "GET /volumes/nas", "{}");
        let images =
            "GET /images/json?filters=%7B%22reference%22%3A%5B%22busybox%22%2C%22alpine%22%5D%7D";
        let found = r#"[{"RepoTags":["alpine:3.21"]}]"#;
        let create = answer_to(&mut plugin, &next, images, found);
        let config = body(&create);
        assert_eq!(config["Image"], "alpine:3.21");
        let host = &config["HostConfig"];
        assert_eq!(host["Mounts"][0]["ReadOnly"], true);
        assert_eq!(host["NetworkMode"], "none");
        assert_eq!(host["CapDrop"], json!(["ALL"]));
        assert_eq!(host["AutoRemove"], true);
        let start = answer_to(
            &mut plugin,
            &create,
            "POST /containers/create",
            r#"{"Id":"h9"}"#,
        );
        let exec = answer_to(&mut plugin, &start, "POST /containers/h9/start", "");
        assert_eq!(body(&exec)["Cmd"][4], "/volume");
        let run = answer_to(
            &mut plugin,
            &exec,
            "POST /containers/h9/exec",
            r#"{"Id":"e1"}"#,
        );
        let read = answer_to(&mut plugin, &run, "POST /exec/e1/start", FOLDER);
        let shown = page(&read);
        assert!(shown.contains("sub dir") && shown.contains("notes.txt"));
        plugin
    }

    fn row(plugin: &mut DockerPlugin, i: usize) -> Response {
        ui(
            plugin,
            UiEvent::Row {
                id: "browse-files".into(),
                row: i.to_string(),
            },
        )
    }

    #[test]
    fn a_volume_is_read_through_a_helper_removed_on_close() {
        let mut plugin = open();
        // Le nom reste un seul argument, espaces compris ; un lien n'est pas suivi.
        assert!(row(&mut plugin, 1).requests.is_empty(), "lien");
        let folder = row(&mut plugin, 0);
        assert_eq!(body(&folder)["Cmd"][4], "/volume/sub dir");
        let run = answer_to(
            &mut plugin,
            &folder,
            "POST /containers/h9/exec",
            r#"{"Id":"e2"}"#,
        );
        let read = answer_to(&mut plugin, &run, "POST /exec/e2/start", "=ok\r\n");
        assert!(page(&read).contains("Dossier vide"));
        let close = calls(&click(&mut plugin, "browse-close"));
        assert_eq!(close[0].1, "DELETE /containers/h9?force=1");
        assert!(plugin.browse.is_none());
    }

    #[test]
    fn a_text_file_is_shown_and_an_error_is_told() {
        let mut plugin = open();
        let read = row(&mut plugin, 2);
        assert_eq!(body(&read)["Cmd"][4], "/volume/notes.txt");
        let run = answer_to(
            &mut plugin,
            &read,
            "POST /containers/h9/exec",
            r#"{"Id":"e2"}"#,
        );
        let shown = answer_to(
            &mut plugin,
            &run,
            "POST /exec/e2/start",
            "=ok\r\nbon\u{1b}jour\r\n",
        );
        assert!(page(&shown).contains("bon·jour"));
        let read = row(&mut plugin, 2);
        let run = answer_to(
            &mut plugin,
            &read,
            "POST /containers/h9/exec",
            r#"{"Id":"e3"}"#,
        );
        let shown = answer_to(
            &mut plugin,
            &run,
            "POST /exec/e3/start",
            "sh: permission denied\r\n",
        );
        assert!(page(&shown).contains("permission denied"));
    }

    #[test]
    fn an_expired_helper_is_made_again_once() {
        let mut plugin = open();
        let read = calls(&row(&mut plugin, 0));
        let again = reply(&mut plugin, &read[0].0, 409, r#"{"message":"not running"}"#);
        let start = answer_to(
            &mut plugin,
            &again,
            "POST /containers/create",
            r#"{"Id":"h10"}"#,
        );
        let exec = answer_to(&mut plugin, &start, "POST /containers/h10/start", "");
        assert_eq!(body(&exec)["Cmd"][4], "/volume/sub dir");
        let end = reply(
            &mut plugin,
            &calls(&exec)[0].0,
            409,
            r#"{"message":"not running"}"#,
        );
        assert!(calls(&end).is_empty() && page(&end).contains("not running"));
    }

    #[test]
    fn closing_during_the_creation_leaves_nothing_behind() {
        let mut plugin = tab();
        let start = click(&mut plugin, "browse:nas");
        let next = answer_to(&mut plugin, &start, "GET /volumes/nas", "{}");
        let create = reply(
            &mut plugin,
            &calls(&next)[0].0,
            200,
            r#"[{"RepoTags":["busybox:latest"]}]"#,
        );
        let create = calls(&create)[0].clone();
        let tab = ui(
            &mut plugin,
            UiEvent::Select {
                id: "tab".into(),
                value: crate::Tab::Images.id().into(),
            },
        );
        assert!(!calls(&tab).iter().any(|(_, p)| p.starts_with("DELETE")));
        let late = calls(&reply(&mut plugin, &create.0, 201, r#"{"Id":"h9"}"#));
        assert_eq!(late[0].1, "DELETE /containers/h9?force=1");
    }

    #[test]
    fn the_small_image_is_downloaded_only_on_request() {
        let mut plugin = tab();
        let start = click(&mut plugin, "browse:nas");
        let next = answer_to(&mut plugin, &start, "GET /volumes/nas", "{}");
        let none = reply(&mut plugin, &calls(&next)[0].0, 200, "[]");
        assert!(none.requests.is_empty() && page(&none).contains("Télécharger busybox"));
        let pull = click(&mut plugin, "browse-pull");
        let Some(Request::DockerStream { id, .. }) = pull.requests.first() else {
            panic!("{:?}", pull.requests);
        };
        let done = plugin.handle(Event::DockerEnd {
            id: id.clone(),
            error: None,
        });
        assert_eq!(calls(&done)[0].1, "POST /containers/create");
    }

    #[test]
    fn names_from_a_volume_are_checked() {
        let found = entries("41ed 0 0 ./..\r\n81a4 1 1 ./a/b\r\n81a4 1 1 ./ok\r\nzz 1 1 ./x\r\n");
        let openable: Vec<&str> = found
            .iter()
            .filter(|e| e.kind != Kind::Other)
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(openable, ["ok"]);
        assert!(opened("x", "a\0b", false).lines.is_empty());
    }
}
