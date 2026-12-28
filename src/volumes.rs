//! Onglet Volumes : liste avec les tailles, création et nettoyage. Un volume supprimé perd ses
//! données : rien ne part sans la liste exacte des noms sous les yeux.

use std::collections::BTreeMap;

use roselet_plugin_sdk::api::{ButtonStyle, Icon, Request, TextStyle, View};
use roselet_plugin_sdk::view::text;
use serde_json::{Value, json};

use crate::detail::date;
use crate::resources::{Ask, Filter, Job, MAX_ROWS, Task, grid, lines, mono};
use crate::{Container, DockerPlugin, action, caption, is_container_ref, is_safe_name, size};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Volume {
    pub name: String,
    pub driver: String,
    pub mountpoint: String,
    pub created: String,
    pub project: String,
    /// Créé par Docker pour un conteneur, sans nom choisi.
    pub anonymous: bool,
    /// Options du driver, sans celles qui portent un mot de passe (partage réseau).
    pub options: Vec<(String, String)>,
}

impl Volume {
    /// Un nom de 64 caractères ne se lit pas : son début suffit.
    fn label(&self) -> String {
        if self.anonymous && self.name.len() > 16 {
            format!("{}…", &self.name[..16])
        } else {
            self.name.clone()
        }
    }
}

pub fn volumes(json: &Value) -> Vec<Volume> {
    let word = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let mut found: Vec<Volume> = json["Volumes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let name = v["Name"].as_str().filter(|n| is_container_ref(n))?;
            let labels = &v["Labels"];
            let hex = name.len() == 64 && name.chars().all(|c| c.is_ascii_hexdigit());
            Some(Volume {
                name: name.to_owned(),
                driver: word(&v["Driver"]),
                mountpoint: word(&v["Mountpoint"]),
                created: date(&v["CreatedAt"]),
                project: word(&labels["com.docker.compose.project"]),
                anonymous: hex || labels.get("com.docker.volume.anonymous").is_some(),
                options: v["Options"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(key, value)| (key.clone(), without_password(&word(value))))
                    .collect(),
            })
        })
        .collect();
    found.sort_by(|a, b| (a.anonymous, &a.name).cmp(&(b.anonymous, &b.name)));
    found
}

/// `username=media,password=x` d'un partage : le mot de passe n'est jamais affiché.
fn without_password(value: &str) -> String {
    value
        .split(',')
        .map(|part| match part.split_once('=') {
            Some((key, _)) if key.to_lowercase().contains("pass") => format!("{key}=••••"),
            _ => part.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Tailles de `/system/df` (forme récente ou ancienne) ; -1 = Docker ne sait pas.
pub fn sizes(json: &Value) -> BTreeMap<String, u64> {
    json["VolumeUsage"]["Items"]
        .as_array()
        .or(json["Volumes"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let name = v["Name"].as_str().filter(|n| is_safe_name(n))?;
            Some((name.to_owned(), v["UsageData"]["Size"].as_u64()?))
        })
        .collect()
}

impl DockerPlugin {
    pub(crate) fn volume(&self, name: &str) -> Option<&Volume> {
        self.volumes.iter().find(|v| v.name == name)
    }

    fn volume_users(&self, name: &str) -> Vec<&Container> {
        self.real_containers()
            .filter(|c| c.volumes.iter().any(|v| v == name))
            .collect()
    }

    pub(crate) fn matching_volumes(&self, filter: Filter) -> Vec<&Volume> {
        let wanted = self.res.wanted();
        self.volumes
            .iter()
            .filter(|v| {
                filter != Filter::Unused
                    || (self.res.users_known && self.volume_users(&v.name).is_empty())
            })
            .filter(|v| {
                [&v.name, &v.driver, &v.project]
                    .iter()
                    .any(|field| field.to_lowercase().contains(&wanted))
            })
            .collect()
    }

    fn volume_tasks(&self, volumes: &[&Volume]) -> Job {
        let tasks = volumes.iter().map(|v| Task {
            label: v.label(),
            path: format!("/volumes/{}", v.name),
            bytes: self.volume_sizes.get(&v.name).copied(),
        });
        Job::Delete(tasks.collect())
    }

    pub(crate) fn delete_volume(&self, name: &str) -> Option<Ask> {
        let volume = self.volume(name)?;
        if !self.volume_users(name).is_empty() {
            return None;
        }
        Some(Ask {
            title: self
                .tr(
                    "Supprimer le volume et ses données ?",
                    "Remove the volume and its data?",
                )
                .into(),
            names: vec![volume.name.clone()],
            warning: self.data_loss(),
            danger: true,
            job: self.volume_tasks(&[volume]),
        })
    }

    fn data_loss(&self) -> String {
        self.tr(
            "Les données de ces volumes seront perdues pour de bon : rien ne permet de revenir en arrière.",
            "The data in these volumes will be lost for good: there is no way back.",
        )
        .to_owned()
    }

    fn unused_volumes(&self, anonymous_only: bool) -> Vec<&Volume> {
        self.volumes
            .iter()
            .filter(|v| !anonymous_only || v.anonymous)
            .filter(|v| self.volume_users(&v.name).is_empty())
            .collect()
    }

    /// « 3 volumes · environ 1.2 GB ».
    fn volumes_estimate(&self, volumes: &[&Volume]) -> String {
        if !self.res.users_known {
            return "…".into();
        }
        let count = volumes.len();
        if count == 0 {
            return self.tr("rien à nettoyer", "nothing to clean").into();
        }
        let known: Vec<u64> = volumes
            .iter()
            .filter_map(|v| self.volume_sizes.get(&v.name).copied())
            .collect();
        let place = if known.is_empty() {
            self.tr("taille inconnue", "size unknown").to_owned()
        } else {
            let about = if known.len() < count {
                self.tr("au moins", "at least")
            } else {
                self.tr("environ", "about")
            };
            format!("{about} {}", size(known.iter().sum()))
        };
        format!(
            "{count} volume{} · {place}",
            if count > 1 { "s" } else { "" }
        )
    }

    pub(crate) fn clean_volumes_panel(&self) -> View {
        let line = |what: &str, label: &str, only: bool| {
            let found = self.unused_volumes(only);
            self.clean_line(
                what,
                label,
                self.volumes_estimate(&found),
                !found.is_empty(),
            )
        };
        self.panel(
            self.tr("Nettoyer", "Clean up"),
            vec![
                line(
                    "anonymous",
                    self.tr(
                        "Volumes sans nom qu'aucun conteneur n'utilise",
                        "Unnamed volumes no container uses",
                    ),
                    true,
                ),
                line(
                    "unused",
                    self.tr(
                        "Tous les volumes qu'aucun conteneur n'utilise",
                        "Every volume no container uses",
                    ),
                    false,
                ),
                caption(self.tr(
                    "Une stack arrêtée avec « down » n'a plus de conteneur : ses volumes paraissent inutilisés alors qu'elle les reprendra.",
                    "A stack stopped with \u{201c}down\u{201d} has no container left: its volumes look unused although it will need them again.",
                )),
            ],
        )
    }

    /// La liste affichée est celle qui part : `prune` déciderait seul, et sa règle change
    /// d'une version de Docker à l'autre.
    pub(crate) fn clean_volumes(&self, what: &str) -> Option<Ask> {
        let anonymous = match what {
            "anonymous" => true,
            "unused" => false,
            _ => return None,
        };
        let found = self.unused_volumes(anonymous);
        if found.is_empty() {
            return None;
        }
        Some(Ask {
            title: format!(
                "{} {}",
                self.tr(
                    "Supprimer ces volumes et leurs données ?",
                    "Remove these volumes and their data?"
                ),
                self.volumes_estimate(&found)
            ),
            names: found
                .iter()
                .map(|v| match self.volume_sizes.get(&v.name) {
                    Some(bytes) => format!("{} ({})", v.label(), size(*bytes)),
                    None => v.label(),
                })
                .collect(),
            warning: self.data_loss(),
            danger: true,
            job: self.volume_tasks(&found),
        })
    }

    pub(crate) fn volume_panel(&self) -> View {
        self.panel(
            self.tr("Nouveau volume", "New volume"),
            vec![
                caption(self.tr("Nom", "Name")),
                self.res.input("name", "pgdata"),
                caption(self.tr("Driver (vide : local)", "Driver (empty: local)")),
                self.res.input("volume-driver", "local"),
                action(
                    "res-create",
                    Icon::Plus,
                    self.tr("Créer le volume", "Create the volume"),
                    ButtonStyle::Primary,
                    false,
                ),
            ],
        )
    }

    pub(crate) fn create_volume(&mut self) -> Vec<Request> {
        let name = self.res.field("name").to_owned();
        let driver = match self.res.field("volume-driver") {
            "" => "local".to_owned(),
            driver => driver.to_owned(),
        };
        if !is_container_ref(&name) || name.len() < 2 {
            self.error = Some(
                self.tr(
                    "Nom : au moins deux lettres ou chiffres, puis « . », « _ » et « - ».",
                    "Name: at least two letters or digits, then \u{201c}.\u{201d}, \u{201c}_\u{201d} and \u{201c}-\u{201d}.",
                )
                .into(),
            );
            return Vec::new();
        }
        // Docker répondrait « créé » en rendant celui qui existe.
        if self.volume(&name).is_some() {
            self.error = Some(
                self.tr(
                    "Un volume porte déjà ce nom.",
                    "A volume already has this name.",
                )
                .into(),
            );
            return Vec::new();
        }
        let body = json!({"Name": name, "Driver": driver}).to_string();
        self.call_with("res-done", "POST", "/volumes/create".into(), Some(body))
            .into_iter()
            .collect()
    }

    fn size_cell(&self, name: &str) -> View {
        match self.volume_sizes.get(name) {
            Some(bytes) => text(size(*bytes), TextStyle::Body),
            None if self.waiting.contains_key("volume-sizes") => {
                caption(self.tr("calcul…", "computing…"))
            }
            None => caption("—"),
        }
    }

    fn browse_button(&self, volume: &Volume, compact: bool) -> View {
        action(
            format!("browse:{}", volume.name),
            Icon::Folder,
            self.tr("Parcourir", "Browse"),
            if compact {
                ButtonStyle::Ghost
            } else {
                ButtonStyle::Secondary
            },
            compact,
        )
    }

    fn volume_refusal(&self, used: bool) -> Option<&'static str> {
        used.then_some(self.tr("Utilisé par un conteneur", "Used by a container"))
    }

    pub(crate) fn volumes_grid(&self) -> (View, usize, usize) {
        let found = self.matching_volumes(self.res.filter);
        let total = found.len();
        let rows: Vec<(String, Vec<View>)> = found
            .into_iter()
            .take(MAX_ROWS)
            .map(|v| {
                let users = self.volume_users(&v.name);
                let mut name = vec![text(v.label(), TextStyle::Strong)];
                if !v.project.is_empty() {
                    name.push(caption(format!("stack {}", v.project)));
                } else if v.anonymous {
                    name.push(caption(self.tr("sans nom", "unnamed")));
                }
                (
                    v.name.clone(),
                    vec![
                        lines(name),
                        text(v.driver.clone(), TextStyle::Body),
                        self.users_cell(&users),
                        self.size_cell(&v.name),
                        View::Row {
                            children: vec![
                                self.browse_button(v, true),
                                self.delete_button(
                                    &v.name,
                                    self.volume_refusal(!users.is_empty()),
                                    true,
                                ),
                            ],
                        },
                    ],
                )
            })
            .collect();
        let shown = rows.len();
        let columns = [
            (self.tr("Nom", "Name"), 5),
            ("Driver", 2),
            (self.tr("Utilisé par", "Used by"), 4),
            (self.tr("Taille", "Size"), 2),
            ("", 2),
        ];
        (grid("resources", &columns, rows), shown, total)
    }

    pub(crate) fn volume_view(&self, name: &str) -> Option<Vec<View>> {
        let volume = self.volume(name)?;
        let users = self.volume_users(name);
        let refused = self.volume_refusal(!users.is_empty());
        let mut rows = vec![
            (self.tr("Nom", "Name").to_owned(), mono(name)),
            (
                "Driver".to_owned(),
                text(volume.driver.clone(), TextStyle::Body),
            ),
            (
                self.tr("Dossier du serveur", "Server folder").into(),
                mono(volume.mountpoint.clone()),
            ),
            (self.tr("Taille", "Size").into(), self.size_cell(name)),
            (
                self.tr("Utilisé par", "Used by").into(),
                self.users_cell(&users),
            ),
        ];
        if !volume.created.is_empty() {
            rows.push((
                self.tr("Créé", "Created").into(),
                text(volume.created.clone(), TextStyle::Body),
            ));
        }
        if !volume.project.is_empty() {
            rows.push((
                "Stack".into(),
                text(volume.project.clone(), TextStyle::Body),
            ));
        }
        for (key, value) in &volume.options {
            rows.push((format!("Option {key}"), mono(value.clone())));
        }
        Some(vec![
            self.back_bar(
                &volume.label(),
                vec![
                    self.browse_button(volume, false),
                    self.delete_button(name, refused, false),
                ],
            ),
            self.pairs("volume-facts", rows),
        ])
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::Tab;
    use crate::containers::tests::{calls, click, container, opened, page, reply, ui};
    use roselet_plugin_sdk::api::UiEvent;

    pub(crate) fn tab() -> DockerPlugin {
        let (mut plugin, _) = opened(&json!([]));
        let asked = calls(&ui(
            &mut plugin,
            UiEvent::Select {
                id: "tab".into(),
                value: Tab::Volumes.id().into(),
            },
        ));
        assert_eq!(asked[0].1, "GET /volumes");
        assert_eq!(asked[2].1, "GET /system/df?type=volume&verbose=1");
        let anonymous = "ab".repeat(32);
        let list = json!({"Volumes": [
            {"Name": "pgdata", "Driver": "local", "Mountpoint": "/var/lib/docker/volumes/pgdata/_data"},
            {"Name": anonymous, "Driver": "local"},
            {"Name": "nas", "Driver": "local",
             "Options": {"type": "cifs", "o": "username=media,password=hunter2"}},
            {"Name": "a/../b"}
        ]});
        reply(&mut plugin, &asked[0].0, 200, &list.to_string());
        let mut db = container("d1", "db", "exited", "Exited (0) 2 days ago", "");
        db["Mounts"] =
            json!([{"Type": "volume", "Name": "pgdata"}, {"Type": "bind", "Name": "nas"}]);
        let mut helper = container("h1", "roselet-browse-nas", "running", "Up", "");
        helper["Labels"] = json!({"roselet.browse": "nas"});
        helper["Mounts"] = json!([{"Type": "volume", "Name": "nas"}]);
        reply(
            &mut plugin,
            &asked[1].0,
            200,
            &json!([db, helper]).to_string(),
        );
        let sizes = json!({"VolumeUsage": {"Items": [
            {"Name": "pgdata", "UsageData": {"Size": 5_000_000}},
            {"Name": anonymous, "UsageData": {"Size": 2_000_000}},
            {"Name": "nas", "UsageData": {"Size": -1}}]}});
        reply(&mut plugin, &asked[2].0, 200, &sizes.to_string());
        plugin
    }

    #[test]
    fn volumes_of_stopped_containers_are_kept() {
        let mut plugin = tab();
        assert_eq!(plugin.volumes.len(), 3, "nom dangereux écarté");
        click(&mut plugin, "delete:pgdata");
        assert!(plugin.res.ask.is_none(), "db est arrêté mais l'utilise");

        let panel = page(&click(&mut plugin, "res-clean"));
        assert!(panel.contains("1 volume · environ 2.0 MB"), "{panel}");
        assert!(panel.contains("2 volumes · au moins 2.0 MB"), "{panel}");
        let ask = click(&mut plugin, "clean:unused");
        let shown = page(&ask);
        assert!(shown.contains("nas") && shown.contains("perdues pour de bon"));
        let names = plugin.res.ask.as_ref().unwrap().names.join(" ");
        assert!(
            !names.contains("pgdata") && calls(&ask).is_empty(),
            "{names}"
        );
        let mut paths = Vec::new();
        let mut next = click(&mut plugin, "res-ok");
        while calls(&next)[0].1.starts_with("DELETE") {
            let (id, path) = calls(&next)[0].clone();
            paths.push(path);
            next = reply(&mut plugin, &id, 204, "");
        }
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&"DELETE /volumes/nas".to_owned()));
        assert!(
            page(&next).contains("Au moins 2.0 MB libérés"),
            "{}",
            page(&next)
        );
    }

    #[test]
    fn the_password_of_a_share_is_never_shown() {
        let mut plugin = tab();
        let row = UiEvent::Row {
            id: "resources".into(),
            row: "nas".into(),
        };
        let shown = page(&ui(&mut plugin, row));
        assert!(shown.contains("username=media") && !shown.contains("hunter2"));
    }

    #[test]
    fn a_volume_is_created_only_under_a_free_name() {
        let mut plugin = tab();
        click(&mut plugin, "res-new");
        for (name, sent) in [("pgdata", 0), ("a b", 0), ("photos", 1)] {
            ui(
                &mut plugin,
                UiEvent::Input {
                    id: "res:name".into(),
                    value: name.into(),
                },
            );
            assert_eq!(
                calls(&click(&mut plugin, "res-create")).len(),
                sent,
                "{name}"
            );
        }
    }

    #[test]
    fn sizes_are_read_in_both_forms() {
        let old = json!({"Volumes": [{"Name": "a", "UsageData": {"Size": 7}}, {"Name": "b"}]});
        assert_eq!(sizes(&old), BTreeMap::from([("a".to_owned(), 7)]));
        assert!(sizes(&Value::Null).is_empty());
    }
}
