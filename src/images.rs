//! Onglet Images : liste, fiche avec l'historique, étiquettes, mises à jour disponibles et
//! nettoyage.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde_json::Value;
use sshrust_plugin_sdk::api::{ButtonStyle, Icon, Request, TextStyle, Tone, View};
use sshrust_plugin_sdk::view::{muted, text};

use crate::detail::date;
use crate::form::{is_image_ref, join_command, with_tag};
use crate::history::day;
use crate::resources::{Ask, Filter, Job, MAX_ROWS, Task, encode, grid, lines, mono};
use crate::{
    Container, DockerPlugin, action, caption, daemon_message, is_safe_name, short, size, status,
};

/// Registres interrogés en même temps.
const PARALLEL: usize = 4;
/// Étiquettes vérifiées au plus par clic : Docker Hub limite le nombre de demandes par heure.
const MAX_CHECKS: usize = 60;
/// Une commande de l'historique peut faire des kilooctets.
const MAX_COMMAND: usize = 400;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Image {
    pub id: String,
    /// Noms avec étiquette, utilisables dans un chemin.
    pub tags: Vec<String>,
    /// `dépôt@sha256:…` : ce que le registre avait donné au téléchargement.
    pub digests: Vec<String>,
    pub size: u64,
    /// Place partagée avec d'autres images, si Docker l'a calculée.
    pub shared: Option<u64>,
    pub created: i64,
}

impl Image {
    pub fn name(&self) -> String {
        self.tags.first().cloned().unwrap_or_else(|| {
            let repo = self.digests.first().and_then(|d| d.split('@').next());
            format!("{}:<none>", repo.unwrap_or("<none>"))
        })
    }

    /// Place rendue par sa suppression.
    fn own_size(&self) -> u64 {
        self.size.saturating_sub(self.shared.unwrap_or(0))
    }

    /// Empreintes données par le dépôt de cette étiquette (une image construite sur place, ou
    /// seulement renommée, n'en a pas).
    fn digests_of(&self, tag: &str) -> Vec<&str> {
        self.digests
            .iter()
            .filter_map(|d| d.split_once('@'))
            .filter(|(repo, _)| *repo == repository(tag))
            .map(|(_, digest)| digest)
            .collect()
    }
}

/// Dépôt d'une image nommée avec son étiquette.
fn repository(tag: &str) -> &str {
    split_tag(tag).0
}

/// `localhost:5000/app:2` → (`localhost:5000/app`, `2`).
fn split_tag(name: &str) -> (&str, &str) {
    match name.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => (repo, tag),
        _ => (name, "latest"),
    }
}

pub fn images(json: &Value) -> Vec<Image> {
    let texts = |value: &Value| -> Vec<String> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            // « <none>:<none> » des anciens Docker compris.
            .filter(|name| is_image_ref(name))
            .map(str::to_owned)
            .collect()
    };
    let mut found: Vec<Image> = json
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| {
            let id = i["Id"].as_str().filter(|id| is_safe_name(id))?;
            Some(Image {
                id: id.to_owned(),
                tags: texts(&i["RepoTags"]),
                digests: texts(&i["RepoDigests"]),
                size: i["Size"].as_u64().unwrap_or(0),
                shared: i["SharedSize"].as_u64(),
                created: i["Created"].as_i64().unwrap_or(0),
            })
        })
        .collect();
    found.sort_by_key(|i| (i.tags.is_empty(), i.name()));
    found
}

/// Cache de construction que Docker peut rendre (`/system/df`, forme récente ou ancienne).
pub fn build_cache(json: &Value) -> u64 {
    if let Some(bytes) = json["BuildCacheUsage"]["Reclaimable"].as_u64() {
        return bytes;
    }
    json["BuildCache"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["InUse"].as_bool() != Some(true) && c["Shared"].as_bool() != Some(true))
        .filter_map(|c| c["Size"].as_u64())
        .sum()
}

/// Ce que dit la comparaison d'une étiquette avec son registre.
#[derive(Debug, PartialEq, Eq)]
enum Fresh<'a> {
    Unknown,
    Checking,
    Same,
    Newer,
    /// Aucun registre ne l'a donnée.
    Local,
    Failed(&'a str),
}

/// Empreintes lues dans les registres, à la demande seulement.
#[derive(Debug, Default)]
pub(crate) struct Updates {
    remote: BTreeMap<String, Result<String, String>>,
    queue: VecDeque<String>,
    pending: BTreeMap<String, String>,
    /// Étiquettes laissées de côté par la limite.
    skipped: usize,
}

impl Updates {
    fn is_running(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Le registre a une autre image. Seules les réponses reçues comptent : la question est
    /// posée pour chaque étiquette du serveur à chaque dessin.
    fn newer(&self, image: &Image, tag: &str) -> bool {
        matches!(self.remote.get(tag), Some(Ok(_))) && self.fresh(image, tag) == Fresh::Newer
    }

    fn fresh<'a>(&'a self, image: &Image, tag: &str) -> Fresh<'a> {
        let digests = image.digests_of(tag);
        if digests.is_empty() {
            return Fresh::Local;
        }
        if self.queue.iter().any(|t| t == tag) || self.pending.values().any(|t| t == tag) {
            return Fresh::Checking;
        }
        match self.remote.get(tag) {
            None => Fresh::Unknown,
            Some(Ok(digest)) if digests.contains(&digest.as_str()) => Fresh::Same,
            Some(Ok(_)) => Fresh::Newer,
            Some(Err(reason)) => Fresh::Failed(reason),
        }
    }
}

/// Fiche de l'image ouverte.
#[derive(Debug, Default)]
pub(crate) struct ImageCard {
    info: Value,
    history: Option<Value>,
}

impl DockerPlugin {
    fn image(&self, id: &str) -> Option<&Image> {
        self.images.iter().find(|i| i.id == id)
    }

    fn image_users(&self, id: &str) -> Vec<&Container> {
        self.real_containers()
            .filter(|c| c.image_id == id)
            .collect()
    }

    /// Conteneurs créés avec l'image que porte cette étiquette aujourd'hui.
    pub(crate) fn users_of_tag(&self, tag: &str) -> Vec<String> {
        let Some(image) = self.images.iter().find(|i| i.tags.iter().any(|t| t == tag)) else {
            return Vec::new();
        };
        self.image_users(&image.id)
            .into_iter()
            .map(|c| {
                if c.project.is_empty() {
                    c.name.clone()
                } else {
                    format!("{} (stack {})", c.name, c.project)
                }
            })
            .collect()
    }

    pub(crate) fn matching_images(&self, filter: Filter) -> Vec<&Image> {
        let wanted = self.res.wanted();
        let used: BTreeSet<&str> = self
            .real_containers()
            .map(|c| c.image_id.as_str())
            .collect();
        self.images
            .iter()
            .filter(|i| match filter {
                Filter::All => true,
                Filter::Unused => self.res.users_known && !used.contains(i.id.as_str()),
                Filter::Updates => self.has_update(i),
            })
            .filter(|i| {
                wanted.is_empty()
                    || i.id.contains(&wanted)
                    || i.tags.iter().any(|t| t.to_lowercase().contains(&wanted))
            })
            .collect()
    }

    fn has_update(&self, image: &Image) -> bool {
        image.tags.iter().any(|t| self.updates.newer(image, t))
    }

    // --- Mises à jour ---

    /// Compare chaque étiquette venue d'un registre avec ce qu'il donne aujourd'hui ; les
    /// images utilisées d'abord.
    pub(crate) fn check_updates(&mut self) -> Vec<Request> {
        if self.updates.is_running() {
            return Vec::new();
        }
        let used: BTreeSet<&str> = self
            .real_containers()
            .map(|c| c.image_id.as_str())
            .collect();
        let mut tags: Vec<(bool, &String)> = self
            .images
            .iter()
            .flat_map(|i| {
                let unused = !used.contains(i.id.as_str());
                i.tags
                    .iter()
                    .filter(|t| !i.digests_of(t).is_empty())
                    .map(move |t| (unused, t))
            })
            .collect();
        tags.sort();
        let total = tags.len();
        self.updates = Updates {
            queue: tags
                .into_iter()
                .take(MAX_CHECKS)
                .map(|(_, t)| t.clone())
                .collect(),
            skipped: total.saturating_sub(MAX_CHECKS),
            ..Updates::default()
        };
        if total == 0 {
            self.notice = Some(
                self.tr(
                    "Aucune image ne vient d'un registre.",
                    "No image comes from a registry.",
                )
                .into(),
            );
        }
        self.next_checks()
    }

    fn next_checks(&mut self) -> Vec<Request> {
        let Some(host) = self.host else {
            return Vec::new();
        };
        let mut requests = Vec::new();
        while self.updates.pending.len() < PARALLEL {
            let Some(tag) = self.updates.queue.pop_front() else {
                break;
            };
            let id = self.next_id("update");
            let path = format!("/distribution/{tag}/json");
            self.updates.pending.insert(id.clone(), tag);
            requests.push(Request::Docker {
                id,
                host,
                method: "GET".into(),
                path,
                body: None,
            });
        }
        requests
    }

    /// Réponse d'un registre ; `None` = pas pour les mises à jour.
    pub(crate) fn update_reply(
        &mut self,
        id: &str,
        reply: Result<(u16, &str), &str>,
    ) -> Option<Vec<Request>> {
        let tag = self.updates.pending.remove(id)?;
        let result = match reply {
            Ok((200, body)) => {
                let json: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                match json["Descriptor"]["digest"].as_str() {
                    Some(digest) => Ok(digest.to_owned()),
                    None => Err("?".to_owned()),
                }
            }
            Ok((code, body)) => Err(format!("HTTP {code} : {}", daemon_message(body))),
            Err(reason) => {
                self.updates.queue.clear();
                Err(reason.to_owned())
            }
        };
        self.updates.remote.insert(tag, result);
        Some(self.next_checks())
    }

    fn outdated(&self) -> Vec<String> {
        self.images
            .iter()
            .flat_map(|i| i.tags.iter().filter(|t| self.updates.newer(i, t)).cloned())
            .collect()
    }

    pub(crate) fn update_all(&mut self) -> Vec<Request> {
        self.outdated()
            .iter()
            .flat_map(|tag| self.pull_image(tag))
            .collect()
    }

    pub(crate) fn update_buttons(&self) -> Vec<View> {
        let running = self.updates.is_running();
        let label = if running {
            format!(
                "{} {}",
                self.tr("Vérification… reste", "Checking… left:"),
                self.updates.queue.len() + self.updates.pending.len()
            )
        } else {
            self.tr("Vérifier les mises à jour", "Check for updates")
                .into()
        };
        let mut out = vec![View::Action {
            id: "updates-check".into(),
            icon: Icon::Refresh,
            label,
            style: ButtonStyle::Secondary,
            compact: false,
            enabled: !running && !self.images.is_empty(),
        }];
        let outdated = self.outdated().len();
        if self.res.filter == Filter::Updates && outdated > 0 && !running {
            out.push(action(
                "updates-all",
                Icon::Download,
                &format!("{} ({outdated})", self.tr("Tout télécharger", "Pull all")),
                ButtonStyle::Secondary,
                false,
            ));
        }
        out
    }

    fn fresh_view(&self, image: &Image, tag: &str) -> View {
        match self.updates.fresh(image, tag) {
            Fresh::Unknown => caption("—"),
            Fresh::Checking => caption(self.tr("vérification…", "checking…")),
            Fresh::Same => status(self.tr("À jour", "Up to date"), Tone::Success),
            Fresh::Newer => status(
                self.tr("Mise à jour disponible", "Update available"),
                Tone::Warning,
            ),
            Fresh::Local => caption(self.tr("image locale", "local image")),
            Fresh::Failed(_) => caption(self.tr("vérification impossible", "could not check")),
        }
    }

    // --- Actions ---

    pub(crate) fn pull_typed(&mut self) -> Vec<Request> {
        let image = self.res.field("pull").to_owned();
        if !is_image_ref(&image) {
            self.error = Some(self.bad_name());
            return Vec::new();
        }
        self.error = None;
        self.res.panel = None;
        self.res.empty_fields();
        self.pull_image(&image)
    }

    fn bad_name(&self) -> String {
        self.tr(
            "Image : un nom comme « nginx:1.27 » ou « ghcr.io/equipe/app:2.4 ».",
            "Image: a name such as \u{201c}nginx:1.27\u{201d} or \u{201c}ghcr.io/team/app:2.4\u{201d}.",
        )
        .to_owned()
    }

    /// Ajoute l'étiquette tapée à l'image ouverte.
    pub(crate) fn add_tag(&mut self) -> Vec<Request> {
        let Some(id) = self.res.open.clone() else {
            return Vec::new();
        };
        let name = with_tag(self.res.field("tag"));
        if !is_image_ref(&name) || name.contains('@') {
            self.error = Some(self.bad_name());
            return Vec::new();
        }
        // Docker déplacerait l'étiquette en silence depuis l'autre image.
        if let Some(other) = self.images.iter().find(|i| i.tags.contains(&name)) {
            self.error = Some(if other.id == id {
                self.tr(
                    "L'image porte déjà cette étiquette.",
                    "The image already has this tag.",
                )
                .into()
            } else {
                format!(
                    "{name} {} {}.",
                    self.tr(
                        "est déjà l'étiquette d'une autre image :",
                        "is already the tag of another image:"
                    ),
                    short(&other.id)
                )
            });
            return Vec::new();
        }
        let (repo, tag) = split_tag(&name);
        let path = format!("/images/{id}/tag?repo={}&tag={}", encode(repo), encode(tag));
        self.call("res-done", "POST", path).into_iter().collect()
    }

    /// Boutons qui portent une étiquette de la liste ; `None` = inconnu.
    pub(crate) fn image_click(&mut self, word: &str, tag: &str) -> Option<Vec<Request>> {
        let image = self
            .images
            .iter()
            .find(|i| i.tags.iter().any(|t| t == tag))?;
        match word {
            "update" => Some(self.pull_image(tag)),
            // Retirer la dernière étiquette supprimerait l'image : c'est l'autre bouton.
            "untag" if image.tags.len() > 1 => {
                self.res.ask = Some(Ask {
                    title: self
                        .tr("Retirer cette étiquette ?", "Remove this tag?")
                        .into(),
                    names: vec![tag.to_owned()],
                    warning: self
                        .tr(
                            "L'image reste, avec ses autres étiquettes.",
                            "The image stays, with its other tags.",
                        )
                        .into(),
                    danger: false,
                    job: Job::Delete(vec![Task {
                        label: tag.to_owned(),
                        path: format!("/images/{tag}"),
                        bytes: Some(0),
                    }]),
                });
                Some(Vec::new())
            }
            _ => None,
        }
    }

    /// Sans `force` : Docker refuse si l'image sert encore. Chaque étiquette est retirée, la
    /// dernière emporte l'image.
    pub(crate) fn delete_image(&self, id: &str) -> Option<Ask> {
        let image = self.image(id)?;
        if !self.image_users(id).is_empty() {
            return None;
        }
        let names = if image.tags.is_empty() {
            vec![image.id.clone()]
        } else {
            image.tags.clone()
        };
        let last = names.len() - 1;
        let tasks = names
            .iter()
            .enumerate()
            .map(|(i, name)| Task {
                label: name.clone(),
                path: format!("/images/{name}"),
                bytes: Some(if i == last { image.own_size() } else { 0 }),
            })
            .collect();
        Some(Ask {
            title: format!(
                "{} ({} {})",
                self.tr("Supprimer l'image ?", "Remove the image?"),
                self.tr("environ", "about"),
                size(image.own_size())
            ),
            names,
            warning: self
                .tr(
                    "Une image construite sur place ne pourra pas être retéléchargée.",
                    "An image built on the server cannot be downloaded again.",
                )
                .into(),
            danger: false,
            job: Job::Delete(tasks),
        })
    }

    // --- Nettoyage ---

    pub(crate) fn read_build_cache(&mut self) -> Vec<Request> {
        self.call(
            "build-cache",
            "GET",
            "/system/df?type=build-cache&verbose=1".into(),
        )
        .into_iter()
        .collect()
    }

    /// Images que Docker retirerait, et la place estimée.
    fn unused_images(&self, untagged_only: bool) -> (Vec<&Image>, u64) {
        let used: BTreeSet<&str> = self
            .real_containers()
            .map(|c| c.image_id.as_str())
            .collect();
        let found: Vec<&Image> = self
            .images
            .iter()
            .filter(|i| !used.contains(i.id.as_str()))
            .filter(|i| !untagged_only || i.tags.is_empty())
            .collect();
        let bytes = found.iter().map(|i| i.own_size()).sum();
        (found, bytes)
    }

    fn images_estimate(&self, untagged_only: bool) -> (String, bool) {
        if !self.res.users_known {
            return ("…".into(), false);
        }
        let (found, bytes) = self.unused_images(untagged_only);
        let count = found.len();
        let text = match (count, self.english) {
            (0, _) => self.tr("rien à nettoyer", "nothing to clean").to_owned(),
            (_, false) => format!("{count} image{} · environ {}", plural(count), size(bytes)),
            (_, true) => format!("{count} image{} · about {}", plural(count), size(bytes)),
        };
        (text, count > 0)
    }

    pub(crate) fn clean_images_panel(&self) -> View {
        let (dangling, any_dangling) = self.images_estimate(true);
        let (unused, any_unused) = self.images_estimate(false);
        let (cache, any_cache) = match self.build_cache {
            Some(0) => (
                self.tr("rien à nettoyer", "nothing to clean").to_owned(),
                false,
            ),
            Some(bytes) => (
                format!("{} {}", self.tr("environ", "about"), size(bytes)),
                true,
            ),
            None if self.waiting.contains_key("build-cache") => {
                (self.tr("calcul…", "computing…").to_owned(), false)
            }
            None => (self.tr("taille inconnue", "size unknown").to_owned(), true),
        };
        self.panel(
            self.tr("Nettoyer", "Clean up"),
            vec![
                self.clean_line(
                    "dangling",
                    self.tr("Images sans étiquette", "Images without a tag"),
                    dangling,
                    any_dangling,
                ),
                self.clean_line(
                    "unused",
                    self.tr(
                        "Toutes les images qu'aucun conteneur n'utilise",
                        "Every image no container uses",
                    ),
                    unused,
                    any_unused,
                ),
                self.clean_line(
                    "cache",
                    self.tr("Cache de construction", "Build cache"),
                    cache,
                    any_cache,
                ),
            ],
        )
    }

    pub(crate) fn clean_images(&self, what: &str) -> Option<Ask> {
        let prune = |dangling: &str| {
            let filters = format!(r#"{{"dangling":["{dangling}"]}}"#);
            Job::Prune(format!("/images/prune?filters={}", encode(&filters)))
        };
        let names = |only| {
            self.unused_images(only)
                .0
                .iter()
                .map(|i| match i.tags.is_empty() {
                    true => short(&i.id).to_owned(),
                    false => i.tags.join(", "),
                })
                .collect::<Vec<_>>()
        };
        Some(match what {
            "dangling" => Ask {
                title: format!(
                    "{} {}",
                    self.tr(
                        "Supprimer les images sans étiquette ?",
                        "Remove images without a tag?"
                    ),
                    self.images_estimate(true).0
                ),
                names: names(true),
                warning: String::new(),
                danger: false,
                job: prune("true"),
            },
            "unused" => Ask {
                title: format!(
                    "{} {}",
                    self.tr(
                        "Supprimer toutes les images inutilisées ?",
                        "Remove every unused image?"
                    ),
                    self.images_estimate(false).0
                ),
                names: names(false),
                warning: self
                    .tr(
                        "Celles d'une stack arrêtée avec « down » devront être retéléchargées ; une image construite sur place sera perdue.",
                        "Those of a stack stopped with \u{201c}down\u{201d} will have to be downloaded again; an image built on the server will be lost.",
                    )
                    .into(),
                danger: false,
                job: prune("false"),
            },
            "cache" => Ask {
                title: self
                    .tr("Vider le cache de construction ?", "Empty the build cache?")
                    .into(),
                names: Vec::new(),
                warning: self
                    .tr(
                        "La prochaine construction d'image sera plus longue.",
                        "The next image build will take longer.",
                    )
                    .into(),
                danger: false,
                job: Job::Prune("/build/prune?all=1".into()),
            },
            _ => return None,
        })
    }

    // --- Affichage ---

    pub(crate) fn pull_panel(&self) -> View {
        self.panel(
            self.tr("Télécharger une image", "Pull an image"),
            vec![
                self.res.input("pull", "nginx:1.27"),
                caption(self.tr(
                    "Sans étiquette : « latest ». SSHRUST n'envoie aucun identifiant : un registre privé refusera.",
                    "Without a tag: \u{201c}latest\u{201d}. SSHRUST sends no credentials, so a private registry will refuse.",
                )),
                action(
                    "res-pull",
                    Icon::Download,
                    self.tr("Télécharger", "Pull"),
                    ButtonStyle::Primary,
                    false,
                ),
            ],
        )
    }

    pub(crate) fn images_grid(&self) -> (View, usize, usize) {
        let found = self.matching_images(self.res.filter);
        let total = found.len();
        let mut users: BTreeMap<&str, Vec<&Container>> = BTreeMap::new();
        for c in self.real_containers() {
            users.entry(&c.image_id).or_default().push(c);
        }
        let rows: Vec<(String, Vec<View>)> = found
            .into_iter()
            .take(MAX_ROWS)
            .map(|i| {
                let used = users.get(i.id.as_str()).map_or(&[][..], Vec::as_slice);
                let mut name = vec![text(i.name(), TextStyle::Strong)];
                if i.tags.len() > 1 {
                    let more = i.tags.len() - 1;
                    name.push(caption(format!(
                        "+{more} {}{}",
                        self.tr("étiquette", "tag"),
                        plural(more)
                    )));
                }
                name.push(mono(short(&i.id)));
                // La plus parlante : une mise à jour d'abord, sinon la première étiquette.
                let tag = i
                    .tags
                    .iter()
                    .find(|t| self.updates.newer(i, t))
                    .or(i.tags.first());
                let refused = (!used.is_empty())
                    .then(|| self.tr("Utilisée par un conteneur", "Used by a container"));
                let mut actions = Vec::new();
                if let Some(tag) = tag
                    && self.updates.newer(i, tag)
                {
                    actions.push(View::Action {
                        id: format!("update:{tag}"),
                        icon: Icon::Download,
                        label: self
                            .tr("Télécharger la mise à jour", "Pull the update")
                            .into(),
                        style: ButtonStyle::Ghost,
                        compact: true,
                        enabled: !self.pulls.has(self.host, tag),
                    });
                }
                actions.push(self.delete_button(&i.id, refused, true));
                (
                    i.id.clone(),
                    vec![
                        lines(name),
                        tag.map_or_else(
                            || caption(self.tr("sans étiquette", "no tag")),
                            |tag| self.fresh_view(i, tag),
                        ),
                        self.users_cell(used),
                        lines(vec![
                            text(size(i.size), TextStyle::Body),
                            caption(day(i.created, self.english)),
                        ]),
                        View::Row { children: actions },
                    ],
                )
            })
            .collect();
        let shown = rows.len();
        let columns = [
            ("Image", 5),
            (self.tr("Mise à jour", "Update"), 3),
            (self.tr("Utilisée par", "Used by"), 3),
            (self.tr("Taille", "Size"), 2),
            ("", 2),
        ];
        let table = grid("resources", &columns, rows);
        if self.updates.skipped == 0 {
            return (table, shown, total);
        }
        let note = caption(if self.english {
            format!(
                "{MAX_CHECKS} tags checked, {} left out: registries limit the number of requests.",
                self.updates.skipped
            )
        } else {
            format!(
                "{MAX_CHECKS} étiquettes vérifiées, {} laissées de côté : les registres limitent le nombre de demandes.",
                self.updates.skipped
            )
        });
        let children = vec![note, table];
        (View::Column { children }, shown, total)
    }

    pub(crate) fn inspect_image(&mut self) -> Vec<Request> {
        self.image_card = ImageCard::default();
        let Some(id) = self.res.open.clone() else {
            return Vec::new();
        };
        let info = self.call("image", "GET", format!("/images/{id}/json"));
        let history = self.call("image-history", "GET", format!("/images/{id}/history"));
        info.into_iter().chain(history).collect()
    }

    pub(crate) fn image_read(&mut self, json: &Value) {
        if json["Id"].as_str() == self.res.open.as_deref() {
            self.image_card.info = json.clone();
        }
    }

    pub(crate) fn image_history_read(&mut self, json: &Value) {
        self.image_card.history = Some(json.clone());
    }

    /// `None` = l'image n'est plus là : la liste revient.
    pub(crate) fn image_view(&self, id: &str) -> Option<Vec<View>> {
        let image = self.image(id)?;
        let users = self.image_users(id);
        let refused = (!users.is_empty())
            .then(|| self.tr("Utilisée par un conteneur", "Used by a container"));
        let mut out =
            vec![self.back_bar(&image.name(), vec![self.delete_button(id, refused, false)])];
        out.push(View::Split {
            main: vec![self.image_facts(image, &users), self.layers_view()],
            side: vec![self.tags_view(image)],
        });
        Some(out)
    }

    fn image_facts(&self, image: &Image, users: &[&Container]) -> View {
        let info = &self.image_card.info;
        let config = &info["Config"];
        let plain = |value: String| text(value, TextStyle::Body);
        let mut rows = vec![("ID".to_owned(), mono(image.id.clone()))];
        if let Some(digest) = image.digests.first() {
            let digest = digest.split('@').nth(1).unwrap_or(digest);
            rows.push((self.tr("Empreinte", "Digest").into(), mono(digest)));
        }
        rows.push((
            self.tr("Taille", "Size").into(),
            plain(match image.shared {
                Some(shared) if shared > 0 => format!(
                    "{} ({} {})",
                    size(image.size),
                    size(shared),
                    self.tr("partagés avec d'autres images", "shared with other images")
                ),
                _ => size(image.size),
            }),
        ));
        rows.push((
            self.tr("Utilisée par", "Used by").into(),
            self.users_cell(users),
        ));
        let created = date(&info["Created"]);
        if !created.is_empty() {
            rows.push((self.tr("Créée", "Created").into(), plain(created)));
        }
        let word = |key: &str| info[key].as_str().unwrap_or_default();
        if !word("Os").is_empty() {
            rows.push((
                self.tr("Système", "Platform").into(),
                plain(format!(
                    "{}/{}{}",
                    word("Os"),
                    word("Architecture"),
                    word("Variant")
                )),
            ));
        }
        for (label, key) in [
            (self.tr("Point d'entrée", "Entrypoint"), "Entrypoint"),
            (self.tr("Commande", "Command"), "Cmd"),
        ] {
            let command = join_command(&config[key]);
            if !command.is_empty() {
                rows.push((label.into(), mono(clip(&command))));
            }
        }
        let keys = |value: &Value| -> String {
            let found = value.as_object().into_iter().flatten();
            found
                .map(|(k, _)| k.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let user = config["User"].as_str().unwrap_or_default().to_owned();
        // Les valeurs des variables ne sont pas montrées : elles peuvent être secrètes.
        let env: Vec<&str> = config["Env"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|line| line.split('=').next().unwrap_or(line))
            .collect();
        for (label, value) in [
            (self.tr("Utilisateur", "User"), user),
            (
                self.tr("Ports prévus", "Exposed ports"),
                keys(&config["ExposedPorts"]),
            ),
            ("Volumes", keys(&config["Volumes"])),
            (self.tr("Variables", "Variables"), env.join(", ")),
        ] {
            if !value.is_empty() {
                rows.push((label.into(), mono(clip(&value))));
            }
        }
        self.pairs("image-facts", rows)
    }

    fn tags_view(&self, image: &Image) -> View {
        let mut children = vec![text(self.tr("Étiquettes", "Tags"), TextStyle::Strong)];
        if image.tags.is_empty() {
            children.push(muted(self.tr("Aucune.", "None.")));
        }
        for tag in image.tags.iter().take(MAX_ROWS) {
            let mut end = Vec::new();
            if !image.digests_of(tag).is_empty() {
                end.push(View::Action {
                    id: format!("update:{tag}"),
                    icon: Icon::Download,
                    label: self
                        .tr("Télécharger la dernière version", "Pull the latest version")
                        .into(),
                    style: ButtonStyle::Ghost,
                    compact: true,
                    enabled: !self.pulls.has(self.host, tag),
                });
            }
            if image.tags.len() > 1 {
                end.push(action(
                    format!("untag:{tag}"),
                    Icon::Close,
                    self.tr("Retirer l'étiquette", "Remove the tag"),
                    ButtonStyle::Ghost,
                    true,
                ));
            }
            let mut cell = vec![text(tag.clone(), TextStyle::Body)];
            match self.updates.fresh(image, tag) {
                Fresh::Unknown => {}
                Fresh::Failed(reason) => cell.push(caption(clip(reason))),
                _ => cell.push(self.fresh_view(image, tag)),
            }
            children.push(View::Bar {
                start: vec![lines(cell)],
                end,
            });
        }
        children.push(
            self.res
                .input("tag", self.tr("registre/app:1.0", "registry/app:1.0")),
        );
        children.push(action(
            "res-tag",
            Icon::Plus,
            self.tr("Ajouter l'étiquette", "Add the tag"),
            ButtonStyle::Secondary,
            false,
        ));
        View::Card { children }
    }

    fn layers_view(&self) -> View {
        let Some(history) = &self.image_card.history else {
            return muted(self.tr("Lecture de l'historique…", "Reading the history…"));
        };
        let layers: Vec<&Value> = history.as_array().into_iter().flatten().collect();
        let total = layers.len();
        let rows = layers
            .into_iter()
            .take(MAX_ROWS)
            .enumerate()
            .map(|(i, layer)| {
                let command = layer["CreatedBy"].as_str().unwrap_or_default();
                (
                    i.to_string(),
                    vec![
                        mono(clip(instruction(command))),
                        caption(match layer["Size"].as_u64().unwrap_or(0) {
                            0 => "—".to_owned(),
                            bytes => size(bytes),
                        }),
                        caption(day(layer["Created"].as_i64().unwrap_or(0), self.english)),
                    ],
                )
            })
            .collect();
        let columns = [
            (self.tr("Historique", "History"), 6),
            (self.tr("Taille", "Size"), 1),
            (self.tr("Créée", "Created"), 1),
        ];
        self.cut(grid("image-history", &columns, rows), total)
    }
}

fn plural(count: usize) -> &'static str {
    if count > 1 { "s" } else { "" }
}

fn clip(text: &str) -> String {
    if text.chars().count() <= MAX_COMMAND {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(MAX_COMMAND).collect();
    out.push('…');
    out
}

/// Instruction lisible : l'ancien constructeur écrit `/bin/sh -c #(nop)  CMD ["nginx"]`.
fn instruction(command: &str) -> &str {
    command
        .strip_prefix("/bin/sh -c #(nop)")
        .unwrap_or(command)
        .trim()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tab;
    use crate::containers::tests::{calls, click, container, opened, page, reply, ui};
    use serde_json::json;
    use sshrust_plugin_sdk::Plugin;
    use sshrust_plugin_sdk::api::{Event, Response, UiEvent};

    fn list() -> Value {
        json!([
            {"Id": "sha256:aaaaaaaaaaaaaaaa", "RepoTags": ["nginx:1.27", "web:prod"],
             "RepoDigests": ["nginx@sha256:old"], "Size": 200_000_000u64, "SharedSize": 50_000_000u64,
             "Created": 1_766_000_000},
            {"Id": "sha256:bbbbbbbbbbbbbbbb", "RepoTags": ["redis:7"],
             "RepoDigests": ["redis@sha256:same"], "Size": 40_000_000u64, "SharedSize": 0},
            {"Id": "sha256:cccccccccccccccc", "RepoTags": ["<none>:<none>"], "Size": 10_000_000u64, "SharedSize": -1},
            {"Id": "../../etc", "RepoTags": ["evil:1"], "Size": 1}
        ])
    }

    /// Onglet Images ouvert ; « web » (stack shop) utilise nginx.
    fn tab() -> (DockerPlugin, Response) {
        let (mut plugin, _) = opened(&json!([]));
        let asked = calls(&ui(
            &mut plugin,
            UiEvent::Select {
                id: "tab".into(),
                value: Tab::Images.id().into(),
            },
        ));
        assert_eq!(asked[0].1, "GET /images/json?shared-size=1");
        assert_eq!(asked[1].1, "GET /containers/json?all=1");
        reply(&mut plugin, &asked[0].0, 200, &list().to_string());
        let mut web = container("w1", "web", "running", "Up", "shop");
        web["ImageID"] = json!("sha256:aaaaaaaaaaaaaaaa");
        let read = reply(&mut plugin, &asked[1].0, 200, &json!([web]).to_string());
        (plugin, read)
    }

    fn typed(plugin: &mut DockerPlugin, id: &str, value: &str) {
        ui(
            plugin,
            UiEvent::Input {
                id: id.into(),
                value: value.into(),
            },
        );
    }

    #[test]
    fn images_say_who_uses_them() {
        let (_, read) = tab();
        let page = page(&read);
        assert!(page.contains("nginx:1.27") && page.contains("\"web\""));
        assert!(page.contains("aucun conteneur") && page.contains("sans étiquette"));
        assert!(!page.contains("evil"), "identifiant dangereux écarté");
    }

    #[test]
    fn a_used_image_cannot_be_removed_and_tags_go_one_by_one() {
        let (mut plugin, _) = tab();
        click(&mut plugin, "delete:sha256:aaaaaaaaaaaaaaaa");
        assert!(plugin.res.ask.is_none(), "utilisée par web");

        plugin.containers.clear();
        let ask = click(&mut plugin, "delete:sha256:aaaaaaaaaaaaaaaa");
        assert!(calls(&ask).is_empty() && page(&ask).contains("environ 150.0 MB"));
        let first = calls(&click(&mut plugin, "res-ok"));
        assert_eq!(first.len(), 1, "une à la fois : {first:?}");
        assert_eq!(first[0].1, "DELETE /images/nginx:1.27");
        let second = calls(&reply(&mut plugin, &first[0].0, 200, "[]"));
        assert_eq!(second[0].1, "DELETE /images/web:prod");
        let done = reply(&mut plugin, &second[0].0, 200, "[]");
        assert!(page(&done).contains("150.0 MB libérés"));
        assert_eq!(calls(&done)[0].1, "GET /images/json?shared-size=1");
    }

    #[test]
    fn the_cleanup_announces_the_freed_space() {
        let (mut plugin, _) = tab();
        let panel = click(&mut plugin, "res-clean");
        let cache = calls(&panel)[0].clone();
        assert_eq!(cache.1, "GET /system/df?type=build-cache&verbose=1");
        let shown = page(&panel);
        assert!(shown.contains("1 image · environ 10.0 MB"), "{shown}");
        assert!(shown.contains("2 images · environ 50.0 MB"), "{shown}");
        let body = r#"{"BuildCache":[{"Size":3000000,"InUse":false},{"Size":9,"InUse":true}]}"#;
        assert!(page(&reply(&mut plugin, &cache.0, 200, body)).contains("environ 3.0 MB"));

        let ask = click(&mut plugin, "clean:unused");
        assert!(calls(&ask).is_empty() && page(&ask).contains("redis:7"));
        let prune = calls(&click(&mut plugin, "res-ok"))[0].clone();
        assert_eq!(
            prune.1,
            "POST /images/prune?filters=%7B%22dangling%22%3A%5B%22false%22%5D%7D"
        );
        click(&mut plugin, "clean:dangling");
        assert!(plugin.res.ask.is_none(), "un nettoyage à la fois");
        let done = reply(&mut plugin, &prune.0, 200, r#"{"SpaceReclaimed":48700000}"#);
        assert!(page(&done).contains("Nettoyage terminé : 48.7 MB libérés."));
    }

    #[test]
    fn nothing_is_removed_before_knowing_what_is_used() {
        let (mut plugin, _) = tab();
        plugin.res.users_known = false;
        click(&mut plugin, "clean:unused");
        click(&mut plugin, "delete:sha256:bbbbbbbbbbbbbbbb");
        assert!(plugin.res.ask.is_none());
    }

    #[test]
    fn updates_compare_the_registry_with_what_was_pulled() {
        let (mut plugin, _) = tab();
        let asked = calls(&click(&mut plugin, "updates-check"));
        let paths: Vec<&str> = asked.iter().map(|(_, p)| p.as_str()).collect();
        // « web:prod » n'est qu'un autre nom local ; l'image utilisée passe d'abord.
        assert_eq!(
            paths,
            [
                "GET /distribution/nginx:1.27/json",
                "GET /distribution/redis:7/json"
            ]
        );
        let body = r#"{"Descriptor":{"digest":"sha256:new"}}"#;
        let one = page(&reply(&mut plugin, &asked[0].0, 200, body));
        assert!(one.contains("Mise à jour disponible") && one.contains("vérification…"));
        let refused = r#"{"message":"unauthorized"}"#;
        let two = page(&reply(&mut plugin, &asked[1].0, 401, refused));
        assert!(two.contains("vérification impossible"));
        assert_eq!(plugin.matching_images(Filter::Updates).len(), 1);

        // Mettre à jour : un flux POST, puis la liste des conteneurs restés sur l'ancienne.
        let pull = click(&mut plugin, "update:nginx:1.27");
        let Some(Request::DockerStream { id, path, post, .. }) = pull.requests.first() else {
            panic!("{:?}", pull.requests);
        };
        assert!(*post && path == "/images/create?fromImage=nginx:1.27");
        let id = id.clone();
        let progress = plugin.handle(Event::DockerData {
            id: id.clone(),
            data: "{\"status\":\"Status: Downloaded newer image for nginx:1.27\"}\n".into(),
        });
        assert!(page(&progress).contains("Téléchargement de"));
        let done = plugin.handle(Event::DockerEnd { id, error: None });
        assert!(page(&done).contains("web (stack shop)"), "{}", page(&done));
        assert_eq!(calls(&done)[0].1, "GET /images/json?shared-size=1");
    }

    #[test]
    fn the_card_shows_the_history_and_adds_a_tag() {
        let (mut plugin, _) = tab();
        let open = ui(
            &mut plugin,
            UiEvent::Row {
                id: "resources".into(),
                row: "sha256:aaaaaaaaaaaaaaaa".into(),
            },
        );
        let asked = calls(&open);
        assert_eq!(asked[1].1, "GET /images/sha256:aaaaaaaaaaaaaaaa/history");
        let info = json!({"Id": "sha256:aaaaaaaaaaaaaaaa", "Os": "linux", "Architecture": "arm64",
            "Config": {"Cmd": ["nginx", "-g"], "Env": ["TOKEN=secret-value"]}});
        let shown = page(&reply(&mut plugin, &asked[0].0, 200, &info.to_string()));
        assert!(shown.contains("linux/arm64") && shown.contains("nginx -g"));
        assert!(shown.contains("TOKEN") && !shown.contains("secret-value"));
        let history = json!([{"CreatedBy": "/bin/sh -c #(nop)  CMD [\"nginx\"]", "Size": 0, "Created": 1},
            {"CreatedBy": "COPY . /app", "Size": 2_000_000}]);
        let shown = page(&reply(&mut plugin, &asked[1].0, 200, &history.to_string()));
        assert!(shown.contains("COPY . /app") && !shown.contains("#(nop)"));

        // Une étiquette d'une autre image ne lui est pas prise en silence.
        typed(&mut plugin, "res:tag", "redis:7");
        assert!(calls(&click(&mut plugin, "res-tag")).is_empty());
        typed(&mut plugin, "res:tag", "localhost:5000/web");
        let tag = calls(&click(&mut plugin, "res-tag"));
        assert_eq!(
            tag[0].1,
            "POST /images/sha256:aaaaaaaaaaaaaaaa/tag?repo=localhost%3A5000%2Fweb&tag=latest"
        );
        click(&mut plugin, "untag:web:prod");
        let untag = calls(&click(&mut plugin, "res-ok"));
        assert_eq!(untag[0].1, "DELETE /images/web:prod");
    }

    #[test]
    fn a_typed_image_is_checked_before_it_is_pulled() {
        let (mut plugin, _) = tab();
        click(&mut plugin, "res-new");
        typed(&mut plugin, "res:pull", "ngi nx");
        assert!(click(&mut plugin, "res-pull").requests.is_empty());
        typed(&mut plugin, "res:pull", "nginx");
        let pull = click(&mut plugin, "res-pull");
        assert!(
            matches!(&pull.requests[0], Request::DockerStream { path, .. }
            if path == "/images/create?fromImage=nginx:latest")
        );
        // Un second attend son tour.
        typed(&mut plugin, "res:pull", "alpine");
        let second = click(&mut plugin, "res-pull");
        assert!(second.requests.is_empty() && page(&second).contains("alpine:latest"));
    }

    #[test]
    fn the_build_cache_is_read_in_both_forms() {
        let new = json!({"BuildCacheUsage": {"Reclaimable": 12}, "BuildCache": [{"Size": 5}]});
        assert_eq!(build_cache(&new), 12);
        assert_eq!(build_cache(&json!({"BuildCache": [{"Size": 5}]})), 5);
        assert_eq!(build_cache(&Value::Null), 0);
    }
}
