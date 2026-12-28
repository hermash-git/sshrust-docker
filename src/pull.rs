//! Téléchargement d'une image, suivi couche par couche. Docker répond toujours 200 : un échec
//! est une ligne `{"error": …}` au milieu de l'avancement.

use std::collections::{BTreeMap, VecDeque};

use serde_json::Value;
use sshrust_plugin_sdk::api::{ButtonStyle, Icon, Request, TextStyle, Tone, View};
use sshrust_plugin_sdk::view::text;

use crate::form::with_tag;
use crate::{DockerPlugin, action, caption, size};

/// Part du téléchargement dans l'avancement d'une couche ; le reste est l'extraction.
const DOWNLOAD_SHARE: u64 = 70;
/// Téléchargements en attente au plus.
const MAX_QUEUE: usize = 20;
/// Une ligne d'avancement fait quelques centaines d'octets : au-delà, elle est abandonnée.
const MAX_LINE: usize = 64 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Layer {
    /// Avancement de 0 à 100.
    percent: u64,
    /// Octets reçus et attendus, 0 si Docker ne les a pas dits.
    got: u64,
    total: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Pull {
    pub image: String,
    pub host: u64,
    /// Flux SSHRUST qui porte l'avancement.
    pub id: String,
    /// Conteneurs qui utilisaient l'ancienne image au départ.
    pub users: Vec<String>,
    line: String,
    layers: BTreeMap<String, Layer>,
    /// L'image a changé (« Downloaded newer image »).
    pub changed: bool,
    error: Option<String>,
    cancelled: bool,
}

impl Pull {
    pub fn new(image: &str, host: u64, id: String) -> Self {
        Self {
            image: with_tag(image),
            host,
            id,
            ..Self::default()
        }
    }

    pub fn request(&self) -> Request {
        Request::DockerStream {
            id: self.id.clone(),
            host: self.host,
            path: format!("/images/create?fromImage={}", self.image),
            post: true,
        }
    }

    pub fn cancel(&mut self) -> Request {
        self.cancelled = true;
        Request::DockerCancel {
            id: self.id.clone(),
        }
    }

    /// Ajoute un morceau de la réponse ; une ligne coupée attend sa suite.
    pub fn feed(&mut self, data: &str) {
        for part in data.split_inclusive('\n') {
            self.line.push_str(part);
            if part.ends_with('\n') {
                let line = std::mem::take(&mut self.line);
                self.read(&line);
            } else if self.line.len() > MAX_LINE {
                self.line.clear();
            }
        }
    }

    fn read(&mut self, line: &str) {
        let Ok(json) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if let Some(error) = json["error"].as_str() {
            self.error = Some(error.chars().take(500).collect());
            return;
        }
        let status = json["status"].as_str().unwrap_or_default();
        if status.contains("Downloaded newer image") {
            self.changed = true;
        }
        let Some(id) = json["id"].as_str() else {
            return;
        };
        let known = matches!(
            status,
            "Pulling fs layer"
                | "Waiting"
                | "Downloading"
                | "Verifying Checksum"
                | "Download complete"
                | "Extracting"
                | "Pull complete"
                | "Already exists"
        );
        if !known || (self.layers.len() >= 500 && !self.layers.contains_key(id)) {
            return;
        }
        let progress = &json["progressDetail"];
        let current = progress["current"].as_u64().unwrap_or(0);
        let total = progress["total"].as_u64().unwrap_or(0);
        let share = |of: u64| current.min(total).saturating_mul(of).checked_div(total);
        let layer = self.layers.entry(id.to_owned()).or_default();
        let percent = match status {
            "Downloading" => {
                layer.got = current;
                layer.total = total.max(current);
                share(DOWNLOAD_SHARE).unwrap_or(0)
            }
            "Verifying Checksum" | "Download complete" => {
                layer.got = layer.total;
                DOWNLOAD_SHARE
            }
            "Extracting" => {
                layer.got = layer.total;
                DOWNLOAD_SHARE + share(100 - DOWNLOAD_SHARE).unwrap_or(0)
            }
            "Pull complete" | "Already exists" => {
                layer.got = layer.total;
                100
            }
            _ => 0,
        };
        layer.percent = layer.percent.max(percent);
    }

    /// Fin du flux : `Err` avec la raison.
    pub fn end(&mut self, error: Option<&str>, english: bool) -> Result<(), String> {
        let rest = std::mem::take(&mut self.line);
        self.read(&rest);
        if self.cancelled {
            return Err(if english { "Cancelled." } else { "Annulé." }.into());
        }
        match (self.error.take(), error) {
            (Some(reason), _) => Err(reason),
            (None, Some(reason)) => Err(reason.to_owned()),
            (None, None) => Ok(()),
        }
    }

    fn percent(&self) -> u8 {
        let sum: u64 = self.layers.values().map(|l| l.percent).sum();
        sum.checked_div(self.layers.len() as u64).unwrap_or(0) as u8
    }

    /// Avancement : jauge, couches finies et octets reçus.
    pub fn view(&self, english: bool, cancel: &str) -> View {
        let tr = |fr: &'static str, en: &'static str| if english { en } else { fr };
        let done = self.layers.values().filter(|l| l.percent == 100).count();
        let got: u64 = self.layers.values().map(|l| l.got).sum();
        let total: u64 = self.layers.values().map(|l| l.total).sum();
        let mut detail = if self.layers.is_empty() {
            tr("Connexion au registre…", "Contacting the registry…").to_owned()
        } else {
            format!(
                "{} % · {done}/{} {}",
                self.percent(),
                self.layers.len(),
                tr("couches", "layers")
            )
        };
        if total > 0 {
            detail.push_str(&format!(" · {} / {}", size(got), size(total)));
        }
        View::Notice {
            tone: Tone::Info,
            children: vec![
                View::Bar {
                    start: vec![
                        text(tr("Téléchargement de", "Downloading"), TextStyle::Body),
                        text(self.image.clone(), TextStyle::Strong),
                    ],
                    end: vec![View::Action {
                        id: cancel.into(),
                        icon: Icon::Close,
                        label: tr("Annuler", "Cancel").into(),
                        style: ButtonStyle::Secondary,
                        compact: false,
                        enabled: !self.cancelled,
                    }],
                },
                View::Meter {
                    value: self.percent(),
                    tone: Tone::Info,
                },
                caption(detail),
            ],
        }
    }
}

/// Téléchargements lancés depuis l'onglet Images : un à la fois, les autres attendent.
#[derive(Debug, Default)]
pub(crate) struct Pulls {
    current: Option<Pull>,
    queue: VecDeque<(u64, String, Vec<String>)>,
    /// Résultat des derniers téléchargements, tant qu'il n'est pas fermé.
    results: Vec<(Tone, String)>,
}

impl Pulls {
    pub(crate) fn has(&self, host: Option<u64>, image: &str) -> bool {
        self.current
            .as_ref()
            .is_some_and(|p| Some(p.host) == host && p.image == image)
            || self
                .queue
                .iter()
                .any(|(h, waiting, _)| Some(*h) == host && waiting == image)
    }
}

impl DockerPlugin {
    /// Télécharge ou met à jour une image (nom déjà vérifié).
    pub(crate) fn pull_image(&mut self, image: &str) -> Vec<Request> {
        let Some(host) = self.host else {
            return Vec::new();
        };
        let image = with_tag(image);
        if self.pulls.has(Some(host), &image) || self.pulls.queue.len() >= MAX_QUEUE {
            return Vec::new();
        }
        let users = self.users_of_tag(&image);
        self.pulls.queue.push_back((host, image, users));
        self.next_pull()
    }

    fn next_pull(&mut self) -> Vec<Request> {
        if self.pulls.current.is_some() {
            return Vec::new();
        }
        let Some((host, image, users)) = self.pulls.queue.pop_front() else {
            return Vec::new();
        };
        let mut pull = Pull::new(&image, host, self.next_id("pull"));
        pull.users = users;
        let request = pull.request();
        self.pulls.current = Some(pull);
        vec![request]
    }

    pub(crate) fn pull_click(&mut self, id: &str) -> Option<Vec<Request>> {
        match id {
            "pull-cancel" => Some(
                self.pulls
                    .current
                    .as_mut()
                    .map(Pull::cancel)
                    .into_iter()
                    .collect(),
            ),
            "pull-clear" => {
                self.pulls.queue.clear();
                Some(Vec::new())
            }
            "pull-close" => {
                self.pulls.results.clear();
                Some(Vec::new())
            }
            _ => None,
        }
    }

    /// Morceau d'avancement ; `None` = pas un téléchargement, sinon : la page montre-t-elle
    /// ce téléchargement ?
    pub(crate) fn pull_data(&mut self, id: &str, data: &str) -> Option<bool> {
        if let Some(pull) = self.pulls.current.as_mut().filter(|p| p.id == id) {
            pull.feed(data);
            return Some(self.tab == crate::Tab::Images);
        }
        if self.deploy_pull(id, data) {
            return Some(self.tab == crate::Tab::Containers);
        }
        if self.hooks_pull(id, data) {
            return Some(self.tab == crate::Tab::Compose);
        }
        self.browse_pull(id, data)
            .then_some(self.tab == crate::Tab::Volumes)
    }

    /// Fin d'un téléchargement de l'onglet Images ; `None` = pas pour lui.
    pub(crate) fn pull_ended(&mut self, id: &str, error: Option<&str>) -> Option<Vec<Request>> {
        self.pulls.current.as_ref().filter(|p| p.id == id)?;
        let mut pull = self.pulls.current.take()?;
        let image = pull.image.clone();
        let colon = self.tr(" :", ":");
        let place = if Some(pull.host) == self.host {
            String::new()
        } else {
            format!(" ({})", self.host_name(pull.host))
        };
        let result = match pull.end(error, self.english) {
            Err(reason) => (
                // Une annulation est voulue, ce n'est pas une panne.
                if pull.cancelled {
                    Tone::Info
                } else {
                    Tone::Error
                },
                format!("{image}{place}{colon} {reason}"),
            ),
            Ok(()) if !pull.changed => (
                Tone::Success,
                format!(
                    "{image}{place}{colon} {}",
                    self.tr("déjà à jour.", "already up to date.")
                ),
            ),
            Ok(()) if pull.users.is_empty() => (
                Tone::Success,
                format!(
                    "{image}{place}{colon} {}",
                    self.tr("téléchargée.", "downloaded.")
                ),
            ),
            // Un conteneur garde l'image avec laquelle il a été créé.
            Ok(()) => (
                Tone::Warning,
                format!(
                    "{image}{place}{colon} {} {}. {}",
                    self.tr(
                        "téléchargée. Utilisent encore l'ancienne :",
                        "downloaded. Still on the old one:"
                    ),
                    pull.users.join(", "),
                    self.tr(
                        "Redéployez la stack, ou recréez le conteneur depuis sa fiche.",
                        "Redeploy the stack, or recreate the container from its page."
                    )
                ),
            ),
        };
        self.pulls.results.push(result);
        let extra = self.pulls.results.len().saturating_sub(8);
        self.pulls.results.drain(..extra);
        let mut requests = self.next_pull();
        if self.tab == crate::Tab::Images && self.host == Some(pull.host) {
            requests.extend(self.refresh());
        }
        Some(requests)
    }

    pub(crate) fn pulls_view(&self) -> Vec<View> {
        let mut out = Vec::new();
        if let Some(pull) = &self.pulls.current {
            out.push(pull.view(self.english, "pull-cancel"));
        }
        if !self.pulls.queue.is_empty() {
            let names: Vec<&str> = self
                .pulls
                .queue
                .iter()
                .map(|(_, image, _)| image.as_str())
                .collect();
            out.push(View::Wrap {
                children: vec![
                    caption(format!(
                        "{} {}",
                        self.tr("En attente :", "Waiting:"),
                        names.join(", ")
                    )),
                    action(
                        "pull-clear",
                        Icon::Close,
                        self.tr("Vider la file", "Clear the queue"),
                        ButtonStyle::Ghost,
                        true,
                    ),
                ],
            });
        }
        if !self.pulls.results.is_empty() {
            let worst = [Tone::Error, Tone::Warning, Tone::Success]
                .into_iter()
                .find(|tone| self.pulls.results.iter().any(|(t, _)| t == tone))
                .unwrap_or(Tone::Info);
            let mut children: Vec<View> = self
                .pulls
                .results
                .iter()
                .map(|(tone, line)| {
                    text(
                        line.clone(),
                        match tone {
                            Tone::Error => TextStyle::Error,
                            _ => TextStyle::Body,
                        },
                    )
                })
                .collect();
            children.push(action(
                "pull-close",
                Icon::Check,
                self.tr("Compris", "Got it"),
                ButtonStyle::Secondary,
                false,
            ));
            out.push(View::Notice {
                tone: worst,
                children,
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_is_read_even_when_lines_are_cut() {
        let mut pull = Pull::new("nginx", 1, "p".into());
        assert_eq!(pull.image, "nginx:latest");
        pull.feed("{\"status\":\"Pulling from library/nginx\",\"id\":\"latest\"}\r\n");
        assert!(pull.layers.is_empty(), "l'étiquette n'est pas une couche");
        pull.feed("{\"status\":\"Already exists\",\"progressDetail\":{},\"id\":\"a\"}\n{\"status\":\"Downloa");
        pull.feed("ding\",\"progressDetail\":{\"current\":50,\"total\":100},\"id\":\"b\"}\n");
        assert_eq!(pull.percent(), (100 + 35) / 2);
        pull.feed("pas du JSON\n{\"status\":\"Extracting\",\"progressDetail\":{\"current\":1,\"units\":\"s\"},\"id\":\"b\"}\n");
        assert_eq!(pull.percent(), 85);
        pull.feed("{\"status\":\"Status: Downloaded newer image for nginx:latest\"}");
        assert_eq!(pull.end(None, false), Ok(()));
        assert!(pull.changed, "dernière ligne sans saut de ligne");
    }

    #[test]
    fn an_error_inside_the_answer_is_a_failure() {
        let mut pull = Pull::new("x", 1, "p".into());
        pull.feed("{\"error\":\"denied\"}\n");
        assert_eq!(pull.end(None, false), Err("denied".into()));
        let mut pull = Pull::new("x", 1, "p".into());
        assert_eq!(pull.end(Some("lost"), false), Err("lost".into()));
        pull.cancel();
        assert_eq!(pull.end(None, false), Err("Annulé.".into()));
    }
}
