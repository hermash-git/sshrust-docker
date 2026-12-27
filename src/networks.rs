//! Onglet Réseaux : liste, conteneurs reliés, création et nettoyage.

use serde_json::{Value, json};
use sshrust_plugin_sdk::api::{ButtonStyle, Icon, Request, TextStyle, View};
use sshrust_plugin_sdk::view::{muted, text};

use crate::resources::{Ask, Filter, Job, MAX_ROWS, Task, grid, lines, mono};
use crate::{Container, DockerPlugin, action, caption, is_container_ref, is_safe_name, short};

const DRIVERS: [&str; 3] = ["bridge", "macvlan", "ipvlan"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Network {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: String,
    pub internal: bool,
    /// « 172.18.0.0/16 » et la passerelle, si Docker les donne.
    pub subnets: Vec<(String, String)>,
    pub project: String,
}

impl Network {
    /// Fourni par Docker : il refuse de le supprimer.
    fn is_builtin(&self) -> bool {
        matches!(
            self.name.as_str(),
            "bridge" | "host" | "none" | "ingress" | "docker_gwbridge"
        )
    }
}

pub fn networks(json: &Value) -> Vec<Network> {
    let word = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let mut found: Vec<Network> = json
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| {
            let id = n["Id"].as_str().filter(|id| is_safe_name(id))?;
            Some(Network {
                id: id.to_owned(),
                name: word(&n["Name"]),
                driver: word(&n["Driver"]),
                scope: word(&n["Scope"]),
                internal: n["Internal"].as_bool() == Some(true),
                subnets: n["IPAM"]["Config"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| (word(&c["Subnet"]), word(&c["Gateway"])))
                    .filter(|(subnet, _)| !subnet.is_empty())
                    .collect(),
                project: word(&n["Labels"]["com.docker.compose.project"]),
            })
        })
        .collect();
    found.sort_by_key(|n| (n.is_builtin(), n.name.clone()));
    found
}

/// `172.30.0.0/24` ou `fd00::/64` ; Docker vérifie le reste.
fn is_subnet(text: &str) -> bool {
    text.split_once('/').is_some_and(|(address, bits)| {
        is_address(address) && bits.parse::<u8>().is_ok_and(|b| b <= 128)
    })
}

fn is_address(text: &str) -> bool {
    text.parse::<std::net::IpAddr>().is_ok()
}

impl DockerPlugin {
    /// Conteneurs reliés à ce réseau, arrêtés compris (ils ne redémarreraient plus sans lui).
    fn network_users(&self, name: &str) -> Vec<&Container> {
        self.real_containers()
            .filter(|c| c.networks.iter().any(|(n, _)| n == name))
            .collect()
    }

    pub(crate) fn matching_networks(&self, filter: Filter) -> Vec<&Network> {
        let wanted = self.res.wanted();
        self.networks
            .iter()
            .filter(|n| filter != Filter::Unused || self.is_unused_network(n))
            .filter(|n| {
                [&n.name, &n.driver, &n.project]
                    .iter()
                    .any(|field| field.to_lowercase().contains(&wanted))
                    || n.subnets.iter().any(|(s, _)| s.contains(&wanted))
            })
            .collect()
    }

    fn is_unused_network(&self, network: &Network) -> bool {
        self.res.users_known
            && !network.is_builtin()
            && self.network_users(&network.name).is_empty()
    }

    fn network_refusal(&self, network: &Network) -> Option<&'static str> {
        if network.is_builtin() {
            Some(self.tr("Réseau fourni par Docker", "Network provided by Docker"))
        } else if !self.network_users(&network.name).is_empty() {
            Some(self.tr("Utilisé par un conteneur", "Used by a container"))
        } else {
            None
        }
    }

    fn network_tasks(networks: &[&Network]) -> Job {
        let tasks = networks.iter().map(|n| Task {
            label: n.name.clone(),
            path: format!("/networks/{}", n.id),
            bytes: Some(0),
        });
        Job::Delete(tasks.collect())
    }

    pub(crate) fn delete_network(&self, id: &str) -> Option<Ask> {
        let network = self.networks.iter().find(|n| n.id == id)?;
        if self.network_refusal(network).is_some() {
            return None;
        }
        Some(Ask {
            title: self
                .tr("Supprimer le réseau ?", "Remove the network?")
                .into(),
            names: vec![network.name.clone()],
            warning: String::new(),
            danger: false,
            job: Self::network_tasks(&[network]),
        })
    }

    fn unused_networks(&self) -> Vec<&Network> {
        self.networks
            .iter()
            .filter(|n| self.is_unused_network(n))
            .collect()
    }

    pub(crate) fn clean_networks(&self) -> Option<Ask> {
        let unused = self.unused_networks();
        if unused.is_empty() {
            return None;
        }
        Some(Ask {
            title: self
                .tr(
                    "Supprimer les réseaux inutilisés ?",
                    "Remove unused networks?",
                )
                .into(),
            names: unused.iter().map(|n| n.name.clone()).collect(),
            warning: self
                .tr(
                    "Une stack recrée les siens à son prochain déploiement.",
                    "A stack creates its own again on its next deployment.",
                )
                .into(),
            danger: false,
            job: Self::network_tasks(&unused),
        })
    }

    pub(crate) fn clean_networks_panel(&self) -> View {
        let count = self.unused_networks().len();
        let detail = if !self.res.users_known {
            "…".into()
        } else if count == 0 {
            self.tr("rien à nettoyer", "nothing to clean").into()
        } else {
            format!(
                "{count} · {}",
                self.tr("aucune place à libérer", "no space to free")
            )
        };
        self.panel(
            self.tr("Nettoyer", "Clean up"),
            vec![self.clean_line(
                "unused",
                self.tr(
                    "Réseaux qu'aucun conteneur n'utilise",
                    "Networks no container uses",
                ),
                detail,
                count > 0,
            )],
        )
    }

    fn driver(&self) -> &str {
        DRIVERS
            .into_iter()
            .find(|d| *d == self.res.driver)
            .unwrap_or(DRIVERS[0])
    }

    pub(crate) fn network_panel(&self) -> View {
        let driver = self.driver();
        let mut children = vec![
            caption(self.tr("Nom", "Name")),
            self.res.input("name", "backend"),
            caption("Driver"),
            View::Select {
                id: "res:driver".into(),
                options: DRIVERS.iter().map(|d| (*d).to_owned()).collect(),
                selected: Some(driver.into()),
            },
        ];
        if driver != "bridge" {
            children.push(caption(
                self.tr("Interface du serveur (parent)", "Server interface (parent)"),
            ));
            children.push(self.res.input("parent", "eth0"));
        }
        children.extend([
            caption(self.tr(
                "Sous-réseau et passerelle (vides : Docker choisit)",
                "Subnet and gateway (empty: Docker chooses)",
            )),
            self.res.input("subnet", "172.30.0.0/24"),
            self.res.input("gateway", "172.30.0.1"),
            View::Toggle {
                id: "res:internal".into(),
                label: self
                    .tr(
                        "Interne : aucun accès à l'extérieur",
                        "Internal: no access to the outside",
                    )
                    .into(),
                value: self.res.internal,
            },
            action(
                "res-create",
                Icon::Plus,
                self.tr("Créer le réseau", "Create the network"),
                ButtonStyle::Primary,
                false,
            ),
        ]);
        self.panel(self.tr("Nouveau réseau", "New network"), children)
    }

    pub(crate) fn create_network(&mut self) -> Vec<Request> {
        let driver = self.driver().to_owned();
        let [name, subnet, gateway, parent] =
            ["name", "subnet", "gateway", "parent"].map(|k| self.res.field(k).to_owned());
        let problem = if !is_container_ref(&name) {
            Some(self.tr(
                "Nom : lettres, chiffres, « . », « _ » et « - ».",
                "Name: letters, digits, \u{201c}.\u{201d}, \u{201c}_\u{201d} and \u{201c}-\u{201d}.",
            ))
        } else if self.networks.iter().any(|n| n.name == name) {
            // Docker accepterait deux réseaux du même nom : un conteneur ne saurait lequel choisir.
            Some(self.tr(
                "Un réseau porte déjà ce nom.",
                "A network already has this name.",
            ))
        } else if !subnet.is_empty() && !is_subnet(&subnet) {
            Some(self.tr(
                "Sous-réseau : une plage comme « 172.30.0.0/24 ».",
                "Subnet: a range such as \u{201c}172.30.0.0/24\u{201d}.",
            ))
        } else if !gateway.is_empty() && (subnet.is_empty() || !is_address(&gateway)) {
            Some(self.tr(
                "Passerelle : une adresse du sous-réseau, qu'il faut donner aussi.",
                "Gateway: an address of the subnet, which is needed too.",
            ))
        } else if driver != "bridge" && !is_container_ref(&parent) {
            Some(self.tr(
                "Interface du serveur : un nom comme « eth0 ».",
                "Server interface: a name such as \u{201c}eth0\u{201d}.",
            ))
        } else {
            None
        };
        if let Some(problem) = problem {
            self.error = Some(problem.into());
            return Vec::new();
        }
        let mut body = json!({"Name": name, "Driver": driver, "Internal": self.res.internal});
        if !subnet.is_empty() {
            let mut range = json!({"Subnet": subnet});
            if !gateway.is_empty() {
                range["Gateway"] = json!(gateway);
            }
            body["IPAM"] = json!({"Driver": "default", "Config": [range]});
        }
        if driver != "bridge" {
            body["Options"] = json!({"parent": parent});
        }
        self.call_with(
            "res-done",
            "POST",
            "/networks/create".into(),
            Some(body.to_string()),
        )
        .into_iter()
        .collect()
    }

    pub(crate) fn networks_grid(&self) -> (View, usize, usize) {
        let found = self.matching_networks(self.res.filter);
        let total = found.len();
        let rows: Vec<(String, Vec<View>)> = found
            .into_iter()
            .take(MAX_ROWS)
            .map(|n| {
                let mut name = vec![text(n.name.clone(), TextStyle::Strong)];
                if !n.project.is_empty() {
                    name.push(caption(format!("stack {}", n.project)));
                }
                let mut kind = vec![text(n.driver.clone(), TextStyle::Body)];
                if n.internal {
                    kind.push(caption(self.tr("interne", "internal")));
                } else if n.scope != "local" {
                    kind.push(caption(n.scope.clone()));
                }
                let subnets: Vec<&str> = n.subnets.iter().map(|(s, _)| s.as_str()).collect();
                (
                    n.id.clone(),
                    vec![
                        lines(name),
                        lines(kind),
                        mono(if subnets.is_empty() {
                            "—".into()
                        } else {
                            subnets.join(", ")
                        }),
                        if n.is_builtin() && self.network_users(&n.name).is_empty() {
                            caption(self.tr("fourni par Docker", "provided by Docker"))
                        } else {
                            self.users_cell(&self.network_users(&n.name))
                        },
                        self.delete_button(&n.id, self.network_refusal(n), true),
                    ],
                )
            })
            .collect();
        let shown = rows.len();
        let columns = [
            (self.tr("Nom", "Name"), 4),
            ("Driver", 2),
            (self.tr("Sous-réseau", "Subnet"), 3),
            (self.tr("Utilisé par", "Used by"), 4),
            ("", 1),
        ];
        (grid("resources", &columns, rows), shown, total)
    }

    pub(crate) fn network_card(&self, id: &str) -> Option<Vec<View>> {
        let network = self.networks.iter().find(|n| n.id == id)?;
        let refusal = self.network_refusal(network);
        let mut out =
            vec![self.back_bar(&network.name, vec![self.delete_button(id, refusal, false)])];
        let plain = |value: &str| text(value, TextStyle::Body);
        let mut rows = vec![
            ("ID".to_owned(), mono(short(id))),
            ("Driver".to_owned(), plain(&network.driver)),
            (self.tr("Portée", "Scope").into(), plain(&network.scope)),
        ];
        for (subnet, gateway) in &network.subnets {
            rows.push((
                self.tr("Sous-réseau", "Subnet").into(),
                mono(subnet.clone()),
            ));
            if !gateway.is_empty() {
                rows.push((
                    self.tr("Passerelle", "Gateway").into(),
                    mono(gateway.clone()),
                ));
            }
        }
        rows.push((
            self.tr("Accès à l'extérieur", "Outside access").into(),
            plain(if network.internal {
                self.tr("non (interne)", "no (internal)")
            } else {
                self.tr("oui", "yes")
            }),
        ));
        if !network.project.is_empty() {
            rows.push(("Stack".into(), plain(&network.project)));
        }
        out.push(self.pairs("network-facts", rows));
        let users = self.network_users(&network.name);
        if users.is_empty() {
            out.push(muted(if self.res.users_known {
                self.tr("Aucun conteneur relié.", "No connected container.")
            } else {
                self.tr("Chargement…", "Loading…")
            }));
            return Some(out);
        }
        let total = users.len();
        let rows = users
            .into_iter()
            .take(MAX_ROWS)
            .map(|c| {
                let address = c
                    .networks
                    .iter()
                    .find(|(n, _)| *n == network.name)
                    .map_or("", |(_, ip)| ip.as_str());
                let (state, tone) = self.state_of(c);
                (
                    c.id.clone(),
                    vec![
                        text(c.name.clone(), TextStyle::Strong),
                        crate::status(state, tone),
                        mono(if address.is_empty() { "—" } else { address }),
                    ],
                )
            })
            .collect();
        let columns = [
            (self.tr("Conteneur", "Container"), 3),
            (self.tr("État", "State"), 2),
            (self.tr("Adresse", "Address"), 2),
        ];
        out.push(self.cut(grid("network-users", &columns, rows), total));
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tab;
    use crate::containers::tests::{calls, click, container, opened, page, reply, ui};
    use sshrust_plugin_sdk::api::{Request, UiEvent};

    fn tab() -> DockerPlugin {
        let (mut plugin, _) = opened(&json!([]));
        let asked = calls(&ui(
            &mut plugin,
            UiEvent::Select {
                id: "tab".into(),
                value: Tab::Networks.id().into(),
            },
        ));
        assert_eq!(asked[0].1, "GET /networks");
        let list = json!([
            {"Id": "n0", "Name": "bridge", "Driver": "bridge", "Scope": "local"},
            {"Id": "n1", "Name": "shop_default", "Driver": "bridge", "Scope": "local",
             "IPAM": {"Config": [{"Subnet": "172.18.0.0/16", "Gateway": "172.18.0.1"}]}},
            {"Id": "n2", "Name": "old", "Driver": "bridge", "Scope": "local"},
            {"Id": "a/b", "Name": "evil"}
        ]);
        reply(&mut plugin, &asked[0].0, 200, &list.to_string());
        let mut web = container("w1", "web", "running", "Up", "shop");
        web["NetworkSettings"] = json!({"Networks": {"shop_default": {"IPAddress": "172.18.0.2"}}});
        reply(&mut plugin, &asked[1].0, 200, &json!([web]).to_string());
        plugin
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
    fn only_unused_networks_made_by_someone_are_cleaned() {
        let mut plugin = tab();
        assert_eq!(plugin.networks.len(), 3, "identifiant dangereux écarté");
        for id in ["delete:n0", "delete:n1"] {
            click(&mut plugin, id);
            assert!(plugin.res.ask.is_none(), "{id}");
        }
        let ask = click(&mut plugin, "clean:unused");
        assert!(page(&ask).contains("\"old\""));
        assert!(
            !page(&ask).contains("shop_default"),
            "la question seule : toujours visible"
        );
        let asked = calls(&click(&mut plugin, "res-ok"));
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].1, "DELETE /networks/n2");
        // Un refus est montré avec le nom, pas l'identifiant.
        let refused = r#"{"message":"has active endpoints"}"#;
        let end = page(&reply(&mut plugin, &asked[0].0, 403, refused));
        assert!(end.contains("old : HTTP 403 : has active endpoints"));
    }

    #[test]
    fn the_card_lists_containers_and_their_address() {
        let mut plugin = tab();
        let row = UiEvent::Row {
            id: "resources".into(),
            row: "n1".into(),
        };
        let shown = page(&ui(&mut plugin, row));
        assert!(shown.contains("172.18.0.2") && shown.contains("172.18.0.1"));
        assert!(page(&click(&mut plugin, "res-back")).contains("old"));
    }

    #[test]
    fn a_network_is_checked_then_created() {
        let mut plugin = tab();
        click(&mut plugin, "res-new");
        typed(&mut plugin, "res:name", "old");
        assert!(page(&click(&mut plugin, "res-create")).contains("porte déjà ce nom"));
        typed(&mut plugin, "res:name", "lan");
        typed(&mut plugin, "res:gateway", "10.0.0.1");
        assert!(calls(&click(&mut plugin, "res-create")).is_empty());
        typed(&mut plugin, "res:subnet", "10.0.0.0/24");
        let create = click(&mut plugin, "res-create");
        let Some(Request::Docker { path, body, .. }) = create.requests.first() else {
            panic!("{:?}", create.requests);
        };
        assert_eq!(path, "/networks/create");
        let body: Value = serde_json::from_str(body.as_deref().unwrap()).unwrap();
        assert_eq!(body["IPAM"]["Config"][0]["Gateway"], "10.0.0.1");
        assert_eq!(body["Driver"], "bridge");
        assert!(body.get("Options").is_none());
    }

    #[test]
    fn subnets_are_ranges() {
        for good in ["172.30.0.0/24", "fd00::/64"] {
            assert!(is_subnet(good), "{good}");
        }
        for bad in ["172.30.0.0", "a/24", "10.0.0.0/x", "10.0.0.0/200"] {
            assert!(!is_subnet(bad), "{bad}");
        }
    }
}
