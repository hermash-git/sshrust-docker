//! Ce que les onglets Images, Volumes et Réseaux ont en commun : recherche, filtres, champs,
//! confirmation, suppressions l'une après l'autre et nettoyage avec la place libérée.

use std::collections::{BTreeMap, VecDeque};

use roselet_plugin_sdk::api::{
    ButtonStyle, GridColumn, GridRow, Icon, Request, TabItem, TextStyle, Tone, UiEvent, View,
};
use roselet_plugin_sdk::view::{muted, row, text};
use serde_json::Value;

use crate::form::Field;
use crate::{Container, DockerPlugin, Tab, action, caption, daemon_message, size};

/// Lignes dessinées au plus : une page est limitée à 5 000 éléments.
pub(crate) const MAX_ROWS: usize = 150;
/// Noms écrits au plus dans une confirmation.
const MAX_NAMES: usize = 200;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Filter {
    #[default]
    All,
    Unused,
    Updates,
}

impl Filter {
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Unused => "unused",
            Self::Updates => "updates",
        }
    }
}

/// Panneau ouvert au-dessus de la liste.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Panel {
    /// Télécharger une image, créer un volume ou un réseau.
    New,
    Clean,
}

/// Une suppression : ce que l'utilisateur lit, et le chemin de la demande `DELETE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Task {
    pub label: String,
    pub path: String,
    /// Place rendue si elle est connue.
    pub bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Job {
    Delete(Vec<Task>),
    /// Nettoyage fait par Docker, qui répond avec la place libérée.
    Prune(String),
}

/// Action qui attend une confirmation.
#[derive(Debug, Clone)]
pub(crate) struct Ask {
    pub title: String,
    pub names: Vec<String>,
    /// Conséquence à lire avant de confirmer.
    pub warning: String,
    /// Des données seront perdues pour de bon.
    pub danger: bool,
    pub job: Job,
}

/// Suppressions en cours, l'une après l'autre : chacune est rapide, et une image à plusieurs
/// étiquettes ne disparaît qu'avec la dernière.
#[derive(Debug, Default)]
pub(crate) struct Tasks {
    queue: VecDeque<Task>,
    current: Option<(String, Task)>,
    done: usize,
    freed: u64,
    /// Une taille au moins était inconnue.
    partial: bool,
    errors: Vec<String>,
}

impl Tasks {
    pub(crate) fn is_running(&self) -> bool {
        self.current.is_some()
    }
}

/// État de l'onglet affiché, oublié quand on en change.
#[derive(Debug, Default)]
pub(crate) struct Resources {
    pub filter: Filter,
    pub panel: Option<Panel>,
    /// Ligne ouverte (image, volume ou réseau).
    pub open: Option<String>,
    pub ask: Option<Ask>,
    /// Les conteneurs ont été lus : on sait ce qui est utilisé.
    pub users_known: bool,
    pub outcome: Option<(Tone, String)>,
    pub driver: String,
    pub internal: bool,
    fields: BTreeMap<String, Field>,
}

impl Resources {
    pub(crate) fn field(&self, key: &str) -> &str {
        self.fields.get(key).map_or("", Field::get)
    }

    pub(crate) fn input(&self, key: &str, placeholder: &str) -> View {
        View::Input {
            id: format!("res:{key}"),
            value: self.shown(key),
            placeholder: placeholder.into(),
        }
    }

    fn shown(&self, key: &str) -> String {
        self.fields
            .get(key)
            .map_or_else(String::new, |f| f.shown().to_owned())
    }

    /// Les champs peuvent quitter l'écran : ils reviendront avec leur texte.
    fn park(&mut self) {
        self.fields.values_mut().for_each(Field::park);
    }

    /// Ce qui a été créé ne doit pas être proposé une deuxième fois ; la recherche reste.
    pub(crate) fn empty_fields(&mut self) {
        self.fields.retain(|key, _| key == "search");
    }

    pub(crate) fn wanted(&self) -> String {
        self.field("search").to_lowercase()
    }
}

/// Texte sûr dans un paramètre d'adresse.
pub(crate) fn encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) fn mono(content: impl Into<String>) -> View {
    text(content, TextStyle::MonoCaption)
}

pub(crate) fn lines(children: Vec<View>) -> View {
    View::Lines { children }
}

/// Tableau dont une ligne s'ouvre.
pub(crate) fn grid(id: &str, columns: &[(&str, u16)], rows: Vec<(String, Vec<View>)>) -> View {
    View::Grid {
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
            .map(|(id, cells)| GridRow {
                id,
                cells,
                selected: false,
                checked: None,
            })
            .collect(),
        check_all: None,
    }
}

impl DockerPlugin {
    pub(crate) fn on_resources(&self) -> bool {
        matches!(self.tab, Tab::Images | Tab::Volumes | Tab::Networks)
    }

    /// Lecture de l'onglet : la liste, puis les conteneurs qui disent ce qui est utilisé.
    pub(crate) fn refresh_resources(&mut self) -> Vec<Request> {
        let path = match self.tab {
            Tab::Images => "/images/json?shared-size=1",
            Tab::Volumes => "/volumes",
            _ => "/networks",
        };
        let mut requests: Vec<Request> =
            self.call("list", "GET", path.into()).into_iter().collect();
        requests.extend(self.call("users", "GET", "/containers/json?all=1".into()));
        // Calcul long sur un gros serveur : jamais deux à la fois.
        if self.tab == Tab::Volumes && !self.waiting.contains_key("volume-sizes") {
            let path = "/system/df?type=volume&verbose=1";
            requests.extend(self.call("volume-sizes", "GET", path.into()));
        }
        requests
    }

    /// Conteneurs, sans ceux que « Parcourir » crée pour lire un volume.
    pub(crate) fn real_containers(&self) -> impl Iterator<Item = &Container> {
        self.containers.iter().filter(|c| !c.helper)
    }

    pub(crate) fn resource_ui(&mut self, event: &UiEvent) -> Option<Vec<Request>> {
        if !self.on_resources() {
            return None;
        }
        if let Some(requests) = self.browse_ui(event) {
            return Some(requests);
        }
        match event {
            UiEvent::Input { id, value } => {
                let key = id.strip_prefix("res:")?;
                let field = self.res.fields.entry(key.to_owned()).or_default();
                field.set(value);
                Some(Vec::new())
            }
            UiEvent::Submit { id } => {
                let key = id.strip_prefix("res:")?.to_owned();
                self.res.park();
                Some(match key.as_str() {
                    "pull" => self.pull_typed(),
                    "tag" => self.add_tag(),
                    _ => Vec::new(),
                })
            }
            UiEvent::Select { id, value } if id == "res:filter" => {
                self.res.filter = [Filter::All, Filter::Unused, Filter::Updates]
                    .into_iter()
                    .find(|f| f.id() == value)
                    .unwrap_or_default();
                Some(Vec::new())
            }
            UiEvent::Select { id, value } if id == "res:driver" => {
                self.res.park();
                self.res.driver = value.clone();
                Some(Vec::new())
            }
            UiEvent::Toggle { id, value } if id == "res:internal" => {
                self.res.internal = *value;
                Some(Vec::new())
            }
            UiEvent::Row { id, row } if id == "resources" => {
                self.res.park();
                Some(self.open_resource(row))
            }
            UiEvent::Click { id } => {
                self.res.park();
                self.resource_click(id)
            }
            _ => None,
        }
    }

    pub(crate) fn knows_resource(&self, tab: Tab, id: &str) -> bool {
        match tab {
            Tab::Images => self.images.iter().any(|i| i.id == id),
            Tab::Volumes => self.volumes.iter().any(|v| v.name == id),
            Tab::Networks => self.networks.iter().any(|n| n.id == id),
            _ => false,
        }
    }

    /// Seulement une ligne de la liste : son nom a été vérifié à la lecture.
    pub(crate) fn open_resource(&mut self, id: &str) -> Vec<Request> {
        if !self.knows_resource(self.tab, id) {
            return Vec::new();
        }
        self.res.open = Some(id.to_owned());
        self.res.panel = None;
        self.res.ask = None;
        self.res.fields.remove("tag");
        if self.tab == Tab::Images {
            self.inspect_image()
        } else {
            Vec::new()
        }
    }

    fn resource_click(&mut self, id: &str) -> Option<Vec<Request>> {
        if let Some(requests) = self.pull_click(id) {
            return Some(requests);
        }
        match id {
            "res-new" => self.toggle_panel(Panel::New),
            "res-clean" => {
                self.toggle_panel(Panel::Clean);
                if self.res.panel == Some(Panel::Clean) && self.tab == Tab::Images {
                    return Some(self.read_build_cache());
                }
            }
            "res-panel-close" => {
                self.res.panel = None;
                self.res.ask = None;
            }
            "res-back" => {
                self.res.open = None;
                self.res.ask = None;
            }
            "res-ok" => {
                let ask = self.res.ask.take();
                return Some(ask.map_or_else(Vec::new, |ask| self.run_job(ask.job)));
            }
            "res-cancel" => self.res.ask = None,
            "res-outcome" => self.res.outcome = None,
            "res-pull" => return Some(self.pull_typed()),
            "res-tag" => return Some(self.add_tag()),
            "res-create" if self.tab == Tab::Volumes => return Some(self.create_volume()),
            "res-create" if self.tab == Tab::Networks => return Some(self.create_network()),
            "updates-check" => return Some(self.check_updates()),
            "updates-all" => return Some(self.update_all()),
            _ => {
                let (word, target) = id.split_once(':')?;
                match (self.tab, word) {
                    (_, "clean") => self.res.ask = self.clean_ask(target),
                    (_, "delete") => self.res.ask = self.delete_ask(target),
                    (Tab::Images, _) => return self.image_click(word, target),
                    (Tab::Volumes, "browse") => return Some(self.browse_volume(target)),
                    _ => return None,
                }
            }
        }
        Some(Vec::new())
    }

    fn toggle_panel(&mut self, panel: Panel) {
        self.res.ask = None;
        self.res.panel = (self.res.panel != Some(panel)).then_some(panel);
    }

    /// Une suppression ou un nettoyage est en cours : pas de deuxième en même temps.
    fn cleaning(&self) -> bool {
        self.tasks.is_running() || self.waiting.contains_key("prune")
    }

    fn clean_ask(&self, what: &str) -> Option<Ask> {
        if !self.res.users_known || self.cleaning() {
            return None;
        }
        match self.tab {
            Tab::Images => self.clean_images(what),
            Tab::Volumes => self.clean_volumes(what),
            _ => self.clean_networks(),
        }
    }

    fn delete_ask(&self, id: &str) -> Option<Ask> {
        if !self.res.users_known || self.cleaning() {
            return None;
        }
        match self.tab {
            Tab::Images => self.delete_image(id),
            Tab::Volumes => self.delete_volume(id),
            _ => self.delete_network(id),
        }
    }

    fn run_job(&mut self, job: Job) -> Vec<Request> {
        self.error = None;
        self.res.outcome = None;
        match job {
            Job::Delete(tasks) if !self.tasks.is_running() => {
                self.tasks = Tasks {
                    queue: tasks.into(),
                    ..Tasks::default()
                };
                self.next_task()
            }
            Job::Delete(_) => Vec::new(),
            Job::Prune(path) => self.call("prune", "POST", path).into_iter().collect(),
        }
    }

    fn next_task(&mut self) -> Vec<Request> {
        let Some(host) = self.host else {
            return Vec::new();
        };
        if let Some(task) = self.tasks.queue.pop_front() {
            let id = self.next_id("task");
            let path = task.path.clone();
            self.tasks.current = Some((id.clone(), task));
            return vec![Request::Docker {
                id,
                host,
                method: "DELETE".into(),
                path,
                body: None,
            }];
        }
        let tasks = std::mem::take(&mut self.tasks);
        self.error = (!tasks.errors.is_empty()).then(|| tasks.errors.join("\n"));
        if tasks.done > 0 {
            let mut line = match (tasks.done, self.english) {
                (1, false) => "Supprimé.".to_owned(),
                (1, true) => "Removed.".to_owned(),
                (n, false) => format!("{n} suppressions faites."),
                (n, true) => format!("{n} removals done."),
            };
            if tasks.freed > 0 {
                line.push_str(&format!(
                    " {} {}.",
                    if tasks.partial {
                        self.tr("Au moins", "At least")
                    } else {
                        self.tr("Environ", "About")
                    },
                    self.freed(tasks.freed)
                ));
            }
            self.res.outcome = Some((Tone::Success, line));
        }
        if !self.on_resources() {
            return Vec::new();
        }
        if tasks.done > 0 {
            self.res.open = None;
        }
        self.keep_error = self.error.is_some();
        self.refresh()
    }

    fn freed(&self, bytes: u64) -> String {
        format!("{} {}", size(bytes), self.tr("libérés", "freed"))
    }

    /// Réponse à une suppression ; `None` = pas pour elle.
    pub(crate) fn task_reply(
        &mut self,
        id: &str,
        reply: Result<(u16, &str), &str>,
    ) -> Option<Vec<Request>> {
        if self.tasks.current.as_ref()?.0 != id {
            return None;
        }
        let (_, task) = self.tasks.current.take()?;
        let failure = match reply {
            Ok((200..=299, _)) => None,
            Ok((code, body)) => Some(format!("HTTP {code} : {}", daemon_message(body))),
            Err(reason) => {
                // Plus de connexion : la suite échouerait aussi.
                self.tasks.queue.clear();
                Some(reason.to_owned())
            }
        };
        match failure {
            None => {
                self.tasks.done += 1;
                match task.bytes {
                    Some(bytes) => self.tasks.freed += bytes,
                    None => self.tasks.partial = true,
                }
            }
            Some(reason) => self.tasks.errors.push(format!("{} : {reason}", task.label)),
        }
        Some(self.next_task())
    }

    /// Docker a fini son nettoyage : la place libérée est la sienne, pas une estimation.
    fn pruned(&mut self, json: &Value) -> Vec<Request> {
        let bytes = json["SpaceReclaimed"].as_u64().unwrap_or(0);
        self.error = None;
        self.res.outcome = Some((
            Tone::Success,
            format!(
                "{} {}.",
                self.tr("Nettoyage terminé :", "Cleanup finished:"),
                self.freed(bytes)
            ),
        ));
        let mut requests = self.refresh();
        if self.tab == Tab::Images && self.res.panel == Some(Panel::Clean) {
            requests.extend(self.read_build_cache());
        }
        requests
    }

    /// Réponses des onglets ; `None` = pas pour eux.
    pub(crate) fn resource_reply(&mut self, purpose: &str, json: &Value) -> Option<Vec<Request>> {
        match purpose {
            "users" => {
                self.containers = crate::containers(json);
                self.res.users_known = true;
            }
            "volume-sizes" => self.volume_sizes = crate::volumes::sizes(json),
            "build-cache" => self.build_cache = Some(crate::images::build_cache(json)),
            "image" => self.image_read(json),
            "image-history" => self.image_history_read(json),
            "prune" => return Some(self.pruned(json)),
            "res-done" => {
                self.error = None;
                self.notice = Some(self.tr("Fait.", "Done.").into());
                self.res.panel = None;
                self.res.empty_fields();
                return Some(self.refresh());
            }
            _ => return None,
        }
        Some(Vec::new())
    }

    /// Une demande dont l'échec n'empêche pas d'utiliser l'onglet : la page dit elle-même que
    /// la valeur manque.
    pub(crate) fn resource_failed(&mut self, purpose: &str) -> bool {
        match purpose {
            "volume-sizes" => self.volume_sizes.clear(),
            "build-cache" => self.build_cache = None,
            _ => return false,
        }
        true
    }

    pub(crate) fn resources_view(&self) -> Vec<View> {
        let mut out = Vec::new();
        if let Some((tone, line)) = &self.res.outcome {
            out.push(View::Notice {
                tone: *tone,
                children: vec![View::Bar {
                    start: vec![text(line.clone(), TextStyle::Strong)],
                    end: vec![action(
                        "res-outcome",
                        Icon::Close,
                        self.tr("Fermer", "Close"),
                        ButtonStyle::Ghost,
                        true,
                    )],
                }],
            });
        }
        if self.tab == Tab::Images {
            out.extend(self.pulls_view());
        }
        if self.tab == Tab::Volumes
            && let Some(view) = self.browse_view()
        {
            out.extend(view);
            return out;
        }
        if self.cleaning() {
            let doing = if self.tasks.is_running() {
                format!(
                    "{} {}",
                    self.tr("Suppression… reste", "Removing… left:"),
                    self.tasks.queue.len() + 1
                )
            } else {
                self.tr("Docker nettoie…", "Docker is cleaning up…").into()
            };
            out.push(View::Notice {
                tone: Tone::Info,
                children: vec![text(doing, TextStyle::Body)],
            });
        }
        if let Some(ask) = &self.res.ask {
            out.push(self.res_ask_view(ask));
        }
        let detail = match (&self.res.open, self.tab) {
            (Some(id), Tab::Images) => self.image_view(id),
            (Some(id), Tab::Volumes) => self.volume_view(id),
            (Some(id), _) => self.network_card(id),
            (None, _) => None,
        };
        if let Some(detail) = detail {
            out.extend(detail);
            return out;
        }
        if self.res.ask.is_some() {
            // Seule à l'écran : la page garde son défilement, et au-dessus d'une longue liste la
            // question ne se verrait pas.
            return out;
        }
        out.push(self.res_toolbar());
        if let Some(panel) = self.res.panel {
            out.push(match (panel, self.tab) {
                (Panel::New, Tab::Images) => self.pull_panel(),
                (Panel::New, Tab::Volumes) => self.volume_panel(),
                (Panel::New, _) => self.network_panel(),
                (Panel::Clean, Tab::Images) => self.clean_images_panel(),
                (Panel::Clean, Tab::Volumes) => self.clean_volumes_panel(),
                (Panel::Clean, _) => self.clean_networks_panel(),
            });
            return out;
        }
        let (grid, shown, total) = match self.tab {
            Tab::Images => self.images_grid(),
            Tab::Volumes => self.volumes_grid(),
            _ => self.networks_grid(),
        };
        if shown == 0 {
            out.push(muted(if self.waiting.contains_key("list") {
                self.tr("Chargement…", "Loading…")
            } else {
                self.tr("Rien ne correspond.", "Nothing matches.")
            }));
            return out;
        }
        out.push(grid);
        if total > shown {
            out.push(caption(if self.english {
                format!("{shown} of {total} shown: use the search.")
            } else {
                format!("{shown} affichés sur {total} : utilisez la recherche.")
            }));
        }
        out
    }

    fn res_toolbar(&self) -> View {
        let images = self.tab == Tab::Images;
        let mut filters = if images {
            vec![
                (Filter::All, self.tr("Toutes", "All")),
                (Filter::Unused, self.tr("Inutilisées", "Unused")),
            ]
        } else {
            vec![
                (Filter::All, self.tr("Tous", "All")),
                (Filter::Unused, self.tr("Inutilisés", "Unused")),
            ]
        };
        if images {
            filters.push((Filter::Updates, self.tr("Mises à jour", "Updates")));
        }
        let count = |filter| match self.tab {
            Tab::Images => self.matching_images(filter).len(),
            Tab::Volumes => self.matching_volumes(filter).len(),
            _ => self.matching_networks(filter).len(),
        };
        let items = filters
            .into_iter()
            .map(|(filter, label)| TabItem {
                id: filter.id().into(),
                label: label.into(),
                icon: None,
                // Avant la lecture des conteneurs, « inutilisé » serait faux.
                count: (filter != Filter::Unused || self.res.users_known)
                    .then(|| count(filter) as u32),
            })
            .collect();
        let mut end = Vec::new();
        if images {
            end.extend(self.update_buttons());
        }
        end.push(action(
            "res-clean",
            Icon::Trash,
            self.tr("Nettoyer…", "Clean up…"),
            ButtonStyle::Secondary,
            false,
        ));
        let (icon, label) = if images {
            (Icon::Download, self.tr("Télécharger…", "Pull…"))
        } else {
            (Icon::Plus, self.tr("Créer…", "Create…"))
        };
        end.push(action("res-new", icon, label, ButtonStyle::Primary, false));
        View::Bar {
            start: vec![
                View::Search {
                    id: "res:search".into(),
                    value: self.res.shown("search"),
                    placeholder: self.tr("Rechercher…", "Search…").into(),
                },
                View::Tabs {
                    id: "res:filter".into(),
                    items,
                    selected: self.res.filter.id().into(),
                },
            ],
            end,
        }
    }

    fn res_ask_view(&self, ask: &Ask) -> View {
        let count = ask.names.len();
        let mut names = ask.names[..count.min(MAX_NAMES)].join(", ");
        if count > MAX_NAMES {
            names.push_str(&format!("… (+{})", count - MAX_NAMES));
        }
        let mut children = vec![text(ask.title.clone(), TextStyle::Strong)];
        if !names.is_empty() {
            children.push(mono(names));
        }
        if !ask.warning.is_empty() {
            let style = if ask.danger {
                TextStyle::Error
            } else {
                TextStyle::Muted
            };
            children.push(text(ask.warning.clone(), style));
        }
        children.push(row(vec![
            action(
                "res-ok",
                Icon::Trash,
                self.tr("Confirmer", "Confirm"),
                ButtonStyle::Danger,
                false,
            ),
            action(
                "res-cancel",
                Icon::Close,
                self.tr("Annuler", "Cancel"),
                ButtonStyle::Secondary,
                false,
            ),
        ]));
        View::Notice {
            tone: if ask.danger {
                Tone::Error
            } else {
                Tone::Warning
            },
            children,
        }
    }

    /// Une ligne du panneau de nettoyage : quoi, combien, quelle place.
    pub(crate) fn clean_line(&self, what: &str, label: &str, detail: String, any: bool) -> View {
        View::Bar {
            start: vec![lines(vec![text(label, TextStyle::Body), caption(detail)])],
            end: vec![View::Action {
                id: format!("clean:{what}"),
                icon: Icon::Trash,
                label: self.tr("Nettoyer", "Clean up").into(),
                style: ButtonStyle::Danger,
                compact: false,
                enabled: any && self.res.users_known && !self.cleaning(),
            }],
        }
    }

    pub(crate) fn panel(&self, title: &str, mut children: Vec<View>) -> View {
        let head = View::Bar {
            start: vec![text(title, TextStyle::Strong)],
            end: vec![action(
                "res-panel-close",
                Icon::Close,
                self.tr("Fermer", "Close"),
                ButtonStyle::Ghost,
                true,
            )],
        };
        children.insert(0, head);
        View::Card { children }
    }

    /// Titre d'une fiche avec « Retour ».
    pub(crate) fn back_bar(&self, title: &str, end: Vec<View>) -> View {
        View::Bar {
            start: vec![
                action(
                    "res-back",
                    Icon::Back,
                    self.tr("Retour", "Back"),
                    ButtonStyle::Ghost,
                    false,
                ),
                text(title, TextStyle::Strong),
            ],
            end,
        }
    }

    /// Bouton de suppression, éteint avec la raison quand Docker refuserait.
    pub(crate) fn delete_button(&self, id: &str, refused: Option<&str>, compact: bool) -> View {
        let label = refused.unwrap_or(self.tr("Supprimer", "Remove"));
        View::Action {
            id: format!("delete:{id}"),
            icon: Icon::Trash,
            label: label.to_owned(),
            style: if compact {
                ButtonStyle::Ghost
            } else {
                ButtonStyle::Danger
            },
            compact,
            enabled: refused.is_none() && self.res.users_known && !self.cleaning(),
        }
    }

    /// Qui utilise cette ressource : trois noms, puis le nombre des autres.
    pub(crate) fn users_cell(&self, users: &[&Container]) -> View {
        if !self.res.users_known {
            return caption("…");
        }
        if users.is_empty() {
            return caption(self.tr("aucun conteneur", "no container"));
        }
        let names: Vec<&str> = users.iter().take(3).map(|c| c.name.as_str()).collect();
        let names = names.join(", ");
        match users.len().saturating_sub(3) {
            0 => text(names, TextStyle::Body),
            more => text(format!("{names} +{more}"), TextStyle::Body),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_values_are_encoded() {
        assert_eq!(
            encode(r#"{"dangling":["true"]}"#),
            "%7B%22dangling%22%3A%5B%22true%22%5D%7D"
        );
        assert_eq!(encode("nginx/é"), "nginx%2F%C3%A9");
    }
}
