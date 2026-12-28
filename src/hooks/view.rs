//! Affichage de « Git et webhooks ».

use super::*;

impl DockerPlugin {
    pub(super) fn reach_label(&self, reach: Reach) -> &'static str {
        match reach {
            Reach::Server => self.tr(
                "Depuis ce serveur seulement (127.0.0.1)",
                "From this server only (127.0.0.1)",
            ),
            Reach::Everyone => self.tr(
                "Depuis toutes les adresses du serveur",
                "From every address of the server",
            ),
            Reach::Closed => self.tr("Aucun port ouvert", "No open port"),
        }
    }

    pub(super) fn every_choices(&self) -> Vec<u32> {
        let mut choices = EVERY.to_vec();
        if self.hooks.link.as_ref().is_some_and(|l| l.images) {
            choices.retain(|e| *e == 0 || *e >= IMAGES_EVERY);
        }
        // Un réglage fait à la main reste proposé.
        if let Some(link) = &self.hooks.link
            && !choices.contains(&link.every)
        {
            choices.push(link.every);
        }
        choices
    }

    pub(super) fn every_label(&self, minutes: u32) -> String {
        match minutes {
            0 => self
                .tr("Jamais : webhook seulement", "Never: webhook only")
                .into(),
            60 => self.tr("Toutes les heures", "Every hour").into(),
            1440 => self.tr("Tous les jours", "Every day").into(),
            m if m % 60 == 0 => {
                format!("{} {} h", self.tr("Toutes les", "Every"), m / 60)
            }
            m => format!("{} {m} min", self.tr("Toutes les", "Every")),
        }
    }

    pub(super) fn source_label(&self, images: bool) -> &'static str {
        if images {
            self.tr(
                "Ses images seulement, sans Git",
                "Its images only, without Git",
            )
        } else {
            self.tr(
                "Toute la stack, depuis un dépôt Git",
                "The whole stack, from a Git repository",
            )
        }
    }

    /// `.env` de la stack en place, si ses fichiers peuvent être lus.
    pub(super) fn env_of(&self, project: &str) -> Option<String> {
        if !self.can(Permission::DockerFiles) {
            return None;
        }
        let project = self.projects.iter().find(|p| p.name == project)?;
        let files = self.file_sets(project).into_iter().next()?;
        let (folder, _) = files.first()?.rsplit_once('/')?;
        Some(format!("{folder}/.env"))
    }

    pub(super) fn env_choices(&self) -> Vec<EnvChoice> {
        let mut choices = vec![EnvChoice::Keep];
        let stack = self.hooks.link.as_ref().and_then(|l| l.stack.as_ref());
        if stack.is_some_and(|s| self.env_of(s).is_some()) {
            choices.push(EnvChoice::Copy);
        }
        choices.push(EnvChoice::Write);
        choices
    }

    pub(super) fn env_label(&self, choice: EnvChoice) -> &'static str {
        match choice {
            EnvChoice::Keep if self.hooks.link.as_ref().is_some_and(|l| l.edit) => {
                self.tr("Ne pas y toucher", "Leave it as it is")
            }
            EnvChoice::Keep => self.tr("Aucun", "None"),
            EnvChoice::Copy => self.tr(
                "Copier celui de la stack en place",
                "Copy the one of the current stack",
            ),
            EnvChoice::Write => self.tr("L'écrire ici", "Write it here"),
        }
    }

    pub(crate) fn hooks_view(&self) -> Vec<View> {
        let hooks = &self.hooks;
        let mut out = Vec::new();
        // Une question s'affiche seule : au milieu de la page, elle pourrait être hors de vue.
        if let Some(ask) = &hooks.ask {
            out.push(self.hook_bar(self.tr("Git et webhooks", "Git and webhooks"), true, vec![]));
            out.push(self.hook_ask_view(ask));
            return out;
        }
        if hooks.installing() {
            out.push(self.hook_bar(
                self.tr("Git et webhooks", "Git and webhooks"),
                false,
                vec![],
            ));
            out.push(match &hooks.pull {
                Some(pull) => pull.view(self.english, "hook-pull-cancel"),
                None => muted(match hooks.step {
                    Some(Step::Stop | Step::Remove) => {
                        self.tr("Arrêt du récepteur…", "Stopping the receiver…")
                    }
                    _ => self.tr("Installation du récepteur…", "Installing the receiver…"),
                }),
            });
            return out;
        }
        if let Some(reveal) = &hooks.reveal {
            return self.reveal_view(reveal);
        }
        if let Some(link) = hooks.link.as_ref().filter(|_| hooks.found().is_some()) {
            return self.link_view(link);
        }
        if let Some(past) = hooks.past.as_ref().filter(|_| hooks.found().is_some()) {
            return self.runs_view(past);
        }
        let mut end = Vec::new();
        let ready = hooks.found().is_some_and(|r| r.running) && !hooks.setting;
        if ready {
            end.push(View::Action {
                id: "hook-link".into(),
                icon: Icon::Plus,
                label: self.tr("Relier une stack", "Link a stack").into(),
                style: ButtonStyle::Primary,
                compact: false,
                enabled: hooks.stacks.is_some() && !hooks.busy(),
            });
        }
        out.push(self.hook_bar(
            self.tr("Git et webhooks", "Git and webhooks"),
            hooks.setting,
            end,
        ));
        match &hooks.receiver {
            None if self.error.is_some() => {}
            None => out.push(muted(self.tr("Chargement…", "Loading…"))),
            Some(None) => {
                out.push(self.intro_view());
                out.push(self.setup_view(false));
            }
            Some(Some(_)) if hooks.setting => out.push(self.setup_view(true)),
            Some(Some(receiver)) => {
                out.push(self.linked_view(receiver));
                out.push(self.address_view());
                out.push(self.receiver_view(receiver));
            }
        }
        out
    }

    /// `inside` : la flèche revient à la page du récepteur, sinon à la liste des stacks.
    fn hook_bar(&self, title: &str, inside: bool, end: Vec<View>) -> View {
        let back = match (&self.hooks.ask, inside) {
            (Some(_), _) => "hook-no",
            (None, true) => "hook-back",
            (None, false) => "hook-close",
        };
        View::Bar {
            start: vec![
                action(
                    back,
                    Icon::Back,
                    self.tr("Retour", "Back"),
                    ButtonStyle::Secondary,
                    true,
                ),
                text(title, TextStyle::Title),
            ],
            end,
        }
    }

    fn hook_ask_view(&self, ask: &Ask) -> View {
        let folder = format!("{}/stacks", self.hooks.setup.dir.get());
        let (title, detail, yes) = match ask {
            Ask::Uninstall => (
                self.tr("Désinstaller le récepteur ?", "Uninstall the receiver?")
                    .to_owned(),
                format!(
                    "{} {folder}.",
                    self.tr(
                        "Les stacks continuent de tourner, mais ne se déploient plus toutes seules. Leurs liens sont gardés pour une prochaine installation dans le même dossier. Ne supprimez pas ce dossier, il contient leurs fichiers :",
                        "The stacks keep running but no longer deploy by themselves. Their links are kept for a later installation in the same folder. Do not remove this folder, it holds their files:",
                    )
                ),
                self.tr("Désinstaller", "Uninstall"),
            ),
            Ask::Unlink(project) if self.hooks.linked(project).is_some_and(|s| s.images) => (
                format!("{} {project} ?", self.tr("Délier", "Unlink")),
                self.tr(
                    "Elle continue de tourner et ses fichiers ne changent pas, mais ses images ne sont plus mises à jour. Son historique est effacé et son adresse d'appel ne marche plus.",
                    "It keeps running and its files do not change, but its images are no longer updated. Its history is erased and its call address stops working.",
                )
                .to_owned(),
                self.tr("Délier", "Unlink"),
            ),
            Ask::Unlink(project) => (
                format!("{} {project} ?", self.tr("Délier", "Unlink")),
                format!(
                    "{} {folder}/{project}.",
                    self.tr(
                        "Elle continue de tourner, mais ne se déploie plus depuis Git. Son historique est effacé et son secret ne marche plus. Ses fichiers restent dans",
                        "It keeps running but is no longer deployed from Git. Its history is erased and its secret stops working. Its files stay in",
                    )
                ),
                self.tr("Délier", "Unlink"),
            ),
            Ask::Renew(project) => (
                format!(
                    "{} {project} ?",
                    self.tr("Nouveau secret pour", "New secret for")
                ),
                self.tr(
                    "L'ancien ne marche plus tout de suite : les appels seront refusés jusqu'à ce que le nouveau soit copié là où l'ancien servait.",
                    "The old one stops working at once: calls are refused until the new one is copied where the old one was used.",
                )
                .to_owned(),
                self.tr("Créer un nouveau secret", "Make a new secret"),
            ),
        };
        View::Notice {
            tone: Tone::Warning,
            children: vec![
                text(title, TextStyle::Strong),
                text(detail, TextStyle::Body),
                row(vec![
                    action("hook-yes", Icon::Check, yes, ButtonStyle::Danger, false),
                    action(
                        "hook-no",
                        Icon::Close,
                        self.tr("Annuler", "Cancel"),
                        ButtonStyle::Secondary,
                        false,
                    ),
                ]),
            ],
        }
    }

    fn intro_view(&self) -> View {
        card(vec![
            text(
                self.tr(
                    "Déployer une stack à chaque push",
                    "Deploy a stack on every push",
                ),
                TextStyle::Strong,
            ),
            text(
                self.tr(
                    "Un petit conteneur, le récepteur, lit vos dépôts Git et redéploie les stacks que vous lui reliez : dès que GitHub ou GitLab l'appelle (webhook), ou en regardant le dépôt de temps en temps. Il peut aussi mettre à jour les images d'une stack sans dépôt. Il travaille même quand cette application est fermée.",
                    "A small container, the receiver, reads your Git repositories and redeploys the stacks you link to it: as soon as GitHub or GitLab calls it (webhook), or by looking at the repository from time to time. It can also update the images of a stack without a repository. It works even while this application is closed.",
                ),
                TextStyle::Body,
            ),
            View::Notice {
                tone: Tone::Warning,
                children: vec![text(
                    self.tr(
                        "Il contrôle Docker, donc tout le serveur. Toute personne qui peut pousser sur une branche reliée aussi : ne reliez que des dépôts de confiance.",
                        "It controls Docker, so the whole server. So can anyone who can push to a linked branch: link only repositories you trust.",
                    ),
                    TextStyle::Body,
                )],
            },
        ])
    }

    fn setup_view(&self, installed: bool) -> View {
        let setup = &self.hooks.setup;
        let mut children = vec![text(
            if installed {
                self.tr("Réglages du récepteur", "Receiver settings")
            } else {
                self.tr("Installer le récepteur", "Install the receiver")
            },
            TextStyle::Strong,
        )];
        children.push(caption(
            self.tr("Dossier du serveur", "Folder on the server"),
        ));
        if installed {
            // Les stacks reliées y ont leurs fichiers : en changer les perdrait de vue.
            children.push(text(setup.dir.get(), TextStyle::Mono));
        } else {
            children.push(setup.dir.view("hook:dir".into(), FOLDER));
            children.push(caption(self.tr(
                "Créé s'il n'existe pas. Il gardera les réglages et les fichiers des stacks reliées. Sur un NAS, prenez un dossier de votre volume ; si Docker vient de snap, un dossier de /home.",
                "Made if it does not exist. It will hold the settings and the files of the linked stacks. On a NAS, take a folder of your volume; if Docker comes from snap, a folder in /home.",
            )));
        }
        children.push(caption(self.tr("Qui peut le joindre", "Who can reach it")));
        children.push(View::Select {
            id: "hook:reach".into(),
            options: Reach::ALL
                .into_iter()
                .map(|r| self.reach_label(r).to_owned())
                .collect(),
            selected: Some(self.reach_label(setup.reach).into()),
        });
        children.push(caption(match setup.reach {
            Reach::Server => self.tr(
                "Pour un proxy ou un tunnel installé directement sur le serveur.",
                "For a proxy or a tunnel installed directly on the server.",
            ),
            Reach::Everyone => self.tr(
                "Pour un proxy sur une autre machine. Le récepteur parle en HTTP simple, et Docker ouvre ce port même si un pare-feu comme ufw le ferme.",
                "For a proxy on another machine. The receiver speaks plain HTTP, and Docker opens this port even when a firewall such as ufw closes it.",
            ),
            Reach::Closed => self.tr(
                "Pour un proxy qui tourne dans un conteneur (choisissez son réseau plus bas), ou pour vérifier les dépôts régulièrement sans webhook.",
                "For a proxy running in a container (choose its network below), or to check the repositories regularly without a webhook.",
            ),
        }));
        if setup.reach != Reach::Closed {
            children.push(caption(self.tr("Port du serveur", "Server port")));
            children.push(setup.port.view("hook:port".into(), PORT));
        }
        let default = self.tr("Aucun en particulier", "None in particular");
        let mut networks = vec![default.to_owned()];
        networks.extend(self.hooks.networks.iter().take(100).cloned());
        if !setup.network.is_empty() && !networks.contains(&setup.network) {
            networks.push(setup.network.clone());
        }
        children.push(caption(self.tr("Réseau Docker", "Docker network")));
        children.push(View::Select {
            id: "hook:network".into(),
            options: networks,
            selected: Some(if setup.network.is_empty() {
                default.into()
            } else {
                setup.network.clone()
            }),
        });
        children.push(caption(self.tr(
            "Celui de votre proxy ou de votre tunnel s'il tourne dans un conteneur : il joindra alors le récepteur à http://roselet-hook:8480.",
            "The one of your proxy or tunnel if it runs in a container: it then reaches the receiver at http://roselet-hook:8480.",
        )));
        children.push(action(
            "hook-install",
            if installed {
                Icon::Restart
            } else {
                Icon::Download
            },
            if installed {
                self.tr("Enregistrer et redémarrer", "Save and restart")
            } else {
                self.tr("Installer", "Install")
            },
            ButtonStyle::Primary,
            false,
        ));
        card(children)
    }

    fn receiver_view(&self, receiver: &Receiver) -> View {
        let setup = &self.hooks.setup;
        let act = |id: &str, icon, label: &str, style| View::Action {
            id: id.into(),
            icon,
            label: label.into(),
            style,
            compact: false,
            enabled: !self.hooks.busy(),
        };
        let version = receiver.image.rsplit_once(':').map_or("?", |(_, v)| v);
        let version = version.chars().take(40).collect::<String>();
        let mut end = Vec::new();
        if !receiver.running {
            end.push(act(
                "hook-start",
                Icon::Play,
                self.tr("Démarrer", "Start"),
                ButtonStyle::Primary,
            ));
        }
        if receiver.image != IMAGE {
            end.push(act(
                "hook-install",
                Icon::Upload,
                self.tr("Mettre à jour", "Update"),
                ButtonStyle::Primary,
            ));
        }
        end.push(act(
            "hook-setup",
            Icon::More,
            self.tr("Réglages", "Settings"),
            ButtonStyle::Secondary,
        ));
        end.push(act(
            "hook-uninstall",
            Icon::Trash,
            self.tr("Désinstaller…", "Uninstall…"),
            ButtonStyle::Ghost,
        ));
        let mut reached = Vec::new();
        if setup.reach != Reach::Closed {
            let host = match setup.reach {
                Reach::Server => "127.0.0.1",
                _ => self.tr("adresse-du-serveur", "server-address"),
            };
            reached.push(format!("http://{host}:{}", setup.port.get()));
        }
        if !setup.network.is_empty() {
            reached.push(format!(
                "http://{NAME}:8480 ({} {})",
                self.tr("réseau", "network"),
                setup.network
            ));
        }
        if reached.is_empty() {
            reached.push(self.tr("Aucun port ouvert", "No open port").to_owned());
        }
        card(vec![
            View::Bar {
                start: vec![
                    text(self.tr("Récepteur", "Receiver"), TextStyle::Strong),
                    if receiver.running {
                        status(self.tr("En marche", "Running"), Tone::Success)
                    } else {
                        status(self.tr("Arrêté", "Stopped"), Tone::Warning)
                    },
                    muted(format!("version {version}")),
                ],
                end,
            },
            caption(self.tr("Adresse pour votre proxy", "Address for your proxy")),
            View::Lines {
                children: reached
                    .into_iter()
                    .map(|r| text(r, TextStyle::Mono))
                    .collect(),
            },
            caption(self.tr("Dossier du serveur", "Folder on the server")),
            text(setup.dir.get(), TextStyle::Mono),
        ])
    }

    fn address_view(&self) -> View {
        let address = self.hooks.address.get();
        let mut children = vec![
            text(
                self.tr("Adresse vue d'Internet", "Address seen from the Internet"),
                TextStyle::Strong,
            ),
            caption(self.tr(
                "Celle que GitHub ou GitLab appellera. Votre proxy ou votre tunnel la mène au récepteur ; une seule suffit pour toutes les stacks, avec le chemin ou l'argument que vous voulez : le récepteur reconnaît la stack au secret.",
                "The one GitHub or GitLab will call. Your proxy or tunnel leads it to the receiver; a single one serves every stack, with any path or argument you like: the receiver recognises the stack by its secret.",
            )),
            self.hooks.address.view(
                "hook:address".into(),
                "https://webhook.example.com/roselet",
            ),
            action(
                "hook-address-save",
                Icon::Disk,
                self.tr("Enregistrer", "Save"),
                ButtonStyle::Secondary,
                false,
            ),
        ];
        if !address.is_empty() && !address.starts_with("https://") {
            children.push(text(
                self.tr(
                    "Sans https://, un webhook peut être lu en chemin.",
                    "Without https://, a webhook can be read on its way.",
                ),
                TextStyle::Warning,
            ));
        }
        card(children)
    }

    fn run_state(&self, run: &Run) -> (String, Tone) {
        let (label, tone) = match run.state.as_str() {
            "running" => (self.tr("En cours", "In progress"), Tone::Info),
            "done" => (self.tr("Réussi", "Succeeded"), Tone::Success),
            "failed" if run.step == "git" => (
                self.tr("Échec : dépôt illisible", "Failed: repository not readable"),
                Tone::Error,
            ),
            "failed" if run.step == "pull" => (
                self.tr(
                    "Échec : images non téléchargées",
                    "Failed: images not downloaded",
                ),
                Tone::Error,
            ),
            "failed" => (
                self.tr("Échec du déploiement", "Deployment failed"),
                Tone::Error,
            ),
            "interrupted" => (self.tr("Interrompu", "Interrupted"), Tone::Warning),
            _ => ("?", Tone::Neutral),
        };
        (label.into(), tone)
    }

    fn run_cause(&self, run: &Run) -> &'static str {
        match run.by.as_str() {
            "push" => self.tr("Webhook", "Webhook"),
            "manual" => self.tr("Lancé à la main", "Started by hand"),
            "check" => self.tr("Vérification", "Regular check"),
            _ => "?",
        }
    }

    fn linked_view(&self, receiver: &Receiver) -> View {
        let Some(stacks) = &self.hooks.stacks else {
            return card(vec![muted(if receiver.running {
                self.tr("Chargement…", "Loading…")
            } else {
                self.tr(
                    "Le récepteur est arrêté : aucune stack ne se déploie. Démarrez-le plus bas.",
                    "The receiver is stopped: no stack is deployed. Start it below.",
                )
            })]);
        };
        if stacks.is_empty() {
            return card(vec![
                text(
                    self.tr("Aucune stack reliée", "No linked stack"),
                    TextStyle::Strong,
                ),
                muted(self.tr(
                    "« Relier une stack » la redéploie depuis un dépôt Git, ou met seulement ses images à jour.",
                    "\u{201c}Link a stack\u{201d} redeploys it from a Git repository, or only updates its images.",
                )),
            ]);
        }
        let column = |title: &str, width| GridColumn {
            title: title.into(),
            width,
        };
        let busy = self.hooks.busy();
        let rows =
            stacks.iter().map(|s| {
                let act = |word: &str, icon, label: &str, style| View::Action {
                    id: format!("{word}:{}", s.project),
                    icon,
                    label: label.into(),
                    style,
                    compact: true,
                    enabled: !busy,
                };
                let mut last = Vec::new();
                if s.waiting {
                    last.push(row(vec![status(
                        self.tr("En attente", "Waiting"),
                        Tone::Info,
                    )]));
                } else if let Some(run) = &s.last {
                    let (label, tone) = self.run_state(run);
                    last.push(row(vec![status(label, tone)]));
                }
                match &s.last {
                    Some(run) => last.push(caption(self.when(run.at))),
                    None if !s.waiting => last.push(muted(self.tr("Jamais", "Never"))),
                    None => {}
                }
                let mut calls = vec![if s.seen > 0 {
                    caption(self.when(s.seen))
                } else {
                    caption(self.tr("Aucun reçu", "None received"))
                }];
                if s.every > 0 {
                    calls.push(caption(format!(
                        "{} {}",
                        self.tr("Vérifié :", "Checked:"),
                        self.every_label(s.every).to_lowercase()
                    )));
                }
                GridRow {
                    id: s.project.clone(),
                    cells: vec![
                        View::Lines {
                            children: if s.images {
                                vec![
                                    text(s.project.clone(), TextStyle::Strong),
                                    caption(self.tr(
                                        "Images seulement, sans Git",
                                        "Images only, without Git",
                                    )),
                                ]
                            } else {
                                vec![
                                    text(s.project.clone(), TextStyle::Strong),
                                    text(address::plain(&s.repo), TextStyle::MonoCaption),
                                    caption(format!(
                                        "{} {}{}",
                                        self.tr("branche", "branch"),
                                        s.branch,
                                        if s.key.is_some() {
                                            self.tr(", dépôt privé", ", private repository")
                                        } else {
                                            ""
                                        }
                                    )),
                                ]
                            },
                        },
                        View::Lines { children: last },
                        View::Lines { children: calls },
                        row(vec![
                            act(
                                "hook-deploy",
                                Icon::Play,
                                self.tr("Déployer maintenant", "Deploy now"),
                                ButtonStyle::Primary,
                            ),
                            act(
                                "hook-edit",
                                Icon::More,
                                self.tr("Réglages", "Settings"),
                                ButtonStyle::Secondary,
                            ),
                            act(
                                "hook-renew",
                                Icon::Key,
                                self.tr("Nouveau secret", "New secret"),
                                ButtonStyle::Secondary,
                            ),
                            act(
                                "hook-unlink",
                                Icon::Trash,
                                self.tr("Délier", "Unlink"),
                                ButtonStyle::Ghost,
                            ),
                        ]),
                    ],
                    selected: false,
                    checked: None,
                }
            });
        card(vec![
            View::Grid {
                id: "hook-stacks".into(),
                columns: vec![
                    column("Stack", 34),
                    column(self.tr("Dernier déploiement", "Last deployment"), 26),
                    column(self.tr("Dernier webhook", "Last webhook"), 22),
                    column("", 18),
                ],
                rows: rows.collect(),
                check_all: None,
            },
            caption(self.tr(
                "Cliquez sur une stack pour voir ses déploiements et leur sortie.",
                "Click a stack to see its deployments and their output.",
            )),
        ])
    }

    fn runs_view(&self, past: &Past) -> Vec<View> {
        let busy = self.hooks.busy();
        let mut out = vec![self.hook_bar(
            &past.project,
            true,
            vec![View::Action {
                id: format!("hook-deploy:{}", past.project),
                icon: Icon::Play,
                label: self.tr("Déployer maintenant", "Deploy now").into(),
                style: ButtonStyle::Primary,
                compact: false,
                enabled: !busy,
            }],
        )];
        let Some(runs) = &past.runs else {
            out.push(muted(self.tr("Chargement…", "Loading…")));
            return out;
        };
        if runs.is_empty() {
            out.push(card(vec![muted(
                self.tr("Aucun déploiement pour l'instant.", "No deployment yet."),
            )]));
            return out;
        }
        let column = |title: &str, width| GridColumn {
            title: title.into(),
            width,
        };
        let rows = runs.iter().map(|run| {
            let (label, tone) = self.run_state(run);
            let mut commit = vec![text(
                run.commit.get(..8).unwrap_or(&run.commit),
                TextStyle::Mono,
            )];
            if !run.subject.is_empty() {
                commit.push(caption(run.subject.clone()));
            }
            GridRow {
                id: run.at.to_string(),
                cells: vec![
                    View::Lines {
                        children: vec![
                            text(self.when(run.at), TextStyle::Body),
                            caption(format!("{} s", run.seconds)),
                        ],
                    },
                    row(vec![status(label, tone)]),
                    text(self.run_cause(run), TextStyle::Body),
                    View::Lines { children: commit },
                ],
                selected: past.open == Some(run.at),
                checked: None,
            }
        });
        // Sans choix, la sortie du dernier : celle qu'on vient chercher.
        let shown = past
            .open
            .and_then(|at| runs.iter().find(|r| r.at == at))
            .or(runs.first());
        out.push(card(vec![View::Grid {
            id: "hook-runs".into(),
            columns: vec![
                column(self.tr("Début", "Start"), 28),
                column(self.tr("Résultat", "Result"), 26),
                column(self.tr("Cause", "Cause"), 18),
                column("Commit", 28),
            ],
            rows: rows.collect(),
            check_all: None,
        }]));
        if let Some(run) = shown {
            let mut children = vec![text(
                format!("{} {}", self.tr("Sortie :", "Output:"), self.when(run.at)),
                TextStyle::Strong,
            )];
            children.push(if run.output.trim().is_empty() {
                muted(self.tr("Rien pour l'instant.", "Nothing yet."))
            } else {
                View::Log {
                    lines: run.output.lines().map(str::to_owned).collect(),
                }
            });
            out.push(card(children));
        }
        out
    }

    /// Valeur à copier.
    fn to_copy(id: &str, value: &str) -> View {
        View::Input {
            id: id.into(),
            value: value.into(),
            placeholder: String::new(),
        }
    }

    /// Clé à ajouter au dépôt privé, et où.
    fn key_steps(&self, repo: &str, key: &str) -> Vec<View> {
        let mut steps = vec![text(
            self.tr(
                "Autoriser le récepteur à lire ce dépôt privé",
                "Let the receiver read this private repository",
            ),
            TextStyle::Strong,
        )];
        steps.push(caption(match address::site(repo) {
            address::Site::GitHub => self.tr(
                "1. Ouvrez cette page (Settings › Deploy keys › Add deploy key)",
                "1. Open this page (Settings › Deploy keys › Add deploy key)",
            ),
            address::Site::GitLab => self.tr(
                "1. Ouvrez cette page (Settings › Repository › Deploy keys)",
                "1. Open this page (Settings › Repository › Deploy keys)",
            ),
            address::Site::Other => self.tr(
                "1. Ouvrez les réglages du dépôt, partie clés de déploiement",
                "1. Open the settings of the repository, deploy keys part",
            ),
        }));
        if let Some(page) = address::key_page(repo) {
            steps.push(Self::to_copy("hook:key-page", &page));
        }
        steps.push(caption(self.tr(
            "2. Collez cette clé, sans lui donner le droit d'écrire (write access)",
            "2. Paste this key, without giving it write access",
        )));
        steps.push(Self::to_copy("hook:key", key));
        steps.push(caption(self.tr(
            "Elle ne lit que ce dépôt et n'est pas secrète : vous la retrouverez dans les réglages de la stack. Sa partie privée reste sur le serveur.",
            "It only reads this repository and is not secret: you will find it again in the settings of the stack. Its private half stays on the server.",
        )));
        steps
    }

    /// Webhook à ajouter au dépôt.
    fn webhook_steps(&self, repo: &str, secret: &str) -> Vec<View> {
        let gitlab = address::site(repo) == address::Site::GitLab;
        let mut steps = vec![text(
            self.tr("Déployer à chaque push", "Deploy on every push"),
            TextStyle::Strong,
        )];
        steps.push(caption(match address::site(repo) {
            address::Site::GitHub => self.tr(
                "1. Ouvrez cette page (Settings › Webhooks › Add webhook)",
                "1. Open this page (Settings › Webhooks › Add webhook)",
            ),
            address::Site::GitLab => self.tr(
                "1. Ouvrez cette page (Settings › Webhooks › Add new webhook)",
                "1. Open this page (Settings › Webhooks › Add new webhook)",
            ),
            address::Site::Other => self.tr(
                "1. Ouvrez les réglages du dépôt, partie Webhooks, et ajoutez-en un",
                "1. Open the settings of the repository, Webhooks part, and add one",
            ),
        }));
        if let Some(page) = address::webhook_page(repo) {
            steps.push(Self::to_copy("hook:page", &page));
        }
        steps.push(caption(if gitlab {
            self.tr(
                "2. URL : l'adresse vue d'Internet",
                "2. URL: the address seen from the Internet",
            )
        } else {
            self.tr(
                "2. Payload URL : l'adresse vue d'Internet",
                "2. Payload URL: the address seen from the Internet",
            )
        }));
        steps.push(
            self.hooks
                .address
                .view("hook:address".into(), "https://webhook.example.com/roselet"),
        );
        if gitlab {
            steps.push(caption("3. Secret token"));
            steps.push(Self::to_copy("hook:secret", secret));
            steps.push(caption(self.tr(
                "4. Cochez « Push events » seulement, puis « Add webhook »",
                "4. Tick \u{201c}Push events\u{201d} only, then \u{201c}Add webhook\u{201d}",
            )));
        } else {
            steps.push(caption(self.tr(
                "3. Content type : application/json",
                "3. Content type: application/json",
            )));
            steps.push(caption("4. Secret"));
            steps.push(Self::to_copy("hook:secret", secret));
            steps.push(caption(self.tr(
                "5. Laissez « Just the push event », puis « Add webhook »",
                "5. Leave \u{201c}Just the push event\u{201d}, then \u{201c}Add webhook\u{201d}",
            )));
        }
        steps
    }

    /// Appel simple qui met à jour les images d'une stack sans dépôt.
    fn call_steps(&self, secret: &str) -> Vec<View> {
        let given = self.hooks.address.get();
        let example = "https://webhook.example.com/roselet";
        let address = if given.is_empty() { example } else { given };
        vec![
            text(
                self.tr("Mettre à jour les images", "Update the images"),
                TextStyle::Strong,
            ),
            caption(self.tr(
                "Adresse vue d'Internet (Entrée pour compléter la suite)",
                "Address seen from the Internet (Enter to complete what follows)",
            )),
            self.hooks.address.view("hook:address".into(), example),
            caption(self.tr(
                "À donner à Docker Hub ou à un autre service qui appelle une adresse (méthode POST)",
                "For Docker Hub or another service that calls an address (POST method)",
            )),
            Self::to_copy("hook:call", &address::with_key(address, secret)),
            caption(self.tr(
                "Ou, dans un script : le secret ne passe pas dans l'adresse",
                "Or, in a script: the secret is not in the address",
            )),
            Self::to_copy(
                "hook:curl",
                &format!("curl -X POST -H 'Authorization: Bearer {secret}' '{address}'"),
            ),
            caption(self.tr(
                "Cette adresse contient le secret : ne la publiez pas. Elle permet seulement de télécharger les images de cette stack et de remplacer ses services en marche.",
                "This address holds the secret: do not publish it. It can only download the images of this stack and replace its running services.",
            )),
        ]
    }

    fn reveal_view(&self, reveal: &Reveal) -> Vec<View> {
        let mut out = vec![self.hook_bar(&reveal.project, true, vec![])];
        if reveal.secret.is_some() {
            out.push(View::Notice {
                tone: Tone::Warning,
                children: vec![text(
                    self.tr(
                        "Copiez le secret maintenant : il ne sera plus montré. Perdu, il se remplace avec « Nouveau secret ».",
                        "Copy the secret now: it will not be shown again. If lost, replace it with \u{201c}New secret\u{201d}.",
                    ),
                    TextStyle::Body,
                )],
            });
        }
        if let Some(key) = &reveal.key {
            out.push(card(self.key_steps(&reveal.repo, key)));
        }
        if let Some(secret) = &reveal.secret {
            out.push(card(if reveal.repo.is_empty() {
                self.call_steps(secret)
            } else {
                self.webhook_steps(&reveal.repo, secret)
            }));
            out.push(muted(self.tr(
                "Sans webhook, réglez plutôt une vérification régulière dans les réglages de la stack.",
                "Without a webhook, set a regular check in the settings of the stack instead.",
            )));
        }
        out.push(row(vec![action(
            "hook-back",
            Icon::Check,
            if reveal.secret.is_some() {
                self.tr("J'ai copié le secret", "I copied the secret")
            } else {
                self.tr("J'ai ajouté la clé", "I added the key")
            },
            ButtonStyle::Primary,
            false,
        )]));
        out
    }

    fn link_view(&self, link: &Link) -> Vec<View> {
        let title = if link.edit {
            link.name.get().to_owned()
        } else {
            self.tr("Relier une stack", "Link a stack").to_owned()
        };
        let mut children = Vec::new();
        if !link.edit {
            let new = self.tr("Nouvelle stack", "New stack");
            let mut options = vec![new.to_owned()];
            options.extend(
                self.projects
                    .iter()
                    .filter(|p| self.hooks.linked(&p.name).is_none())
                    .take(150)
                    .map(|p| p.name.clone()),
            );
            children.push(caption("Stack"));
            children.push(View::Select {
                id: "hook:stack".into(),
                options,
                selected: Some(link.stack.clone().unwrap_or_else(|| new.into())),
            });
            if link.stack.is_none() {
                children.push(caption(self.tr("Son nom", "Its name")));
                children.push(link.name.view("hook:name".into(), "mon-site"));
            }
        }
        if link.edit || link.stack.is_some() {
            children.push(caption(self.tr("Ce qui est mis à jour", "What is updated")));
            children.push(if link.edit {
                text(self.source_label(link.images), TextStyle::Body)
            } else {
                View::Select {
                    id: "hook:source".into(),
                    options: [false, true].map(|i| self.source_label(i).into()).into(),
                    selected: Some(self.source_label(link.images).into()),
                }
            });
        }
        if link.images {
            self.images_fields(link, &mut children);
        } else {
            self.git_fields(link, &mut children);
        }
        let mut out = vec![self.hook_bar(&title, true, vec![])];
        let key = self.hooks.linked(link.name.get()).filter(|_| link.edit);
        if let Some(stack) = key
            && let Some(key) = &stack.key
        {
            out.push(card(self.key_steps(&stack.repo, key)));
        }
        let warning = link
            .stack
            .as_ref()
            .filter(|_| !link.images)
            .and_then(|stack| self.binds_view(link, stack));
        // Les dossiers de la stack en place sont connus et l'utilisateur a lu ce qui change.
        let ready = match (&link.stack, &link.binds) {
            _ if link.images => !link.paths.is_empty(),
            (Some(_), None) => false,
            (Some(_), Some(binds)) => binds.is_empty() || link.understood,
            _ => true,
        };
        children.extend(warning);
        children.push(View::Action {
            id: "hook-link-save".into(),
            icon: Icon::Check,
            label: if self.hooks.busy() {
                self.tr("En cours…", "In progress…")
            } else if link.edit {
                self.tr("Enregistrer", "Save")
            } else {
                self.tr("Relier", "Link")
            }
            .into(),
            style: ButtonStyle::Primary,
            compact: false,
            enabled: ready && !self.hooks.busy(),
        });
        children.push(caption(if link.images {
            self.tr(
                "Rien ne change tout de suite : ce sera au prochain appel, ou avec « Déployer maintenant ».",
                "Nothing changes right away: that comes with the next call, or with \u{201c}Deploy now\u{201d}.",
            )
        } else {
            self.tr(
                "Rien n'est déployé tout de suite : ce sera au prochain push, ou avec « Déployer maintenant ».",
                "Nothing is deployed right away: that comes with the next push, or with \u{201c}Deploy now\u{201d}.",
            )
        }));
        out.push(card(children));
        out
    }

    fn every_field(&self, link: &Link, label: &str, children: &mut Vec<View>) {
        children.push(caption(label));
        children.push(View::Select {
            id: "hook:every".into(),
            options: self
                .every_choices()
                .into_iter()
                .map(|e| self.every_label(e))
                .collect(),
            selected: Some(self.every_label(link.every)),
        });
    }

    fn images_fields(&self, link: &Link, children: &mut Vec<View>) {
        children.push(text(
            self.tr(
                "À chaque appel, les images sont téléchargées à nouveau et les services en marche dont l'image a changé sont remplacés. Un service arrêté le reste.",
                "On every call, the images are downloaded again and the running services whose image changed are replaced. A stopped service stays stopped.",
            ),
            TextStyle::Body,
        ));
        children.push(caption(self.tr(
            "Fichiers compose sur le serveur, laissés comme ils sont",
            "Compose files on the server, left as they are",
        )));
        children.push(if link.paths.is_empty() {
            muted(self.tr("Aucun fichier connu", "No known file"))
        } else {
            View::Lines {
                children: link
                    .paths
                    .iter()
                    .map(|p| text(p.as_str(), TextStyle::MonoCaption))
                    .collect(),
            }
        });
        let label = self.tr("Vérifier aussi les images", "Also check the images");
        self.every_field(link, label, children);
    }

    fn git_fields(&self, link: &Link, children: &mut Vec<View>) {
        children.push(caption(self.tr("Dépôt Git", "Git repository")));
        children.push(
            link.repo
                .view("hook:repo".into(), "https://github.com/moi/mon-site"),
        );
        children.push(View::Toggle {
            id: "hook:private".into(),
            label: self.tr("Dépôt privé", "Private repository").into(),
            value: link.private,
        });
        if link.private {
            children.push(caption(self.tr(
                "Le récepteur le lira avec une clé faite pour cette stack, donnée après l'enregistrement. Si votre serveur Git n'utilise pas le port 22, écrivez ssh://git@serveur:port/moi/mon-site.git.",
                "The receiver will read it with a key made for this stack, given once saved. If your Git server does not use port 22, write ssh://git@server:port/me/my-site.git.",
            )));
        }
        children.push(caption(self.tr("Branche", "Branch")));
        children.push(link.branch.view("hook:branch".into(), "main"));
        children.push(caption(self.tr(
            "Fichiers compose dans le dépôt, séparés par des virgules (vide : compose.yml ou docker-compose.yml à la racine)",
            "Compose files inside the repository, separated by commas (empty: compose.yml or docker-compose.yml at the root)",
        )));
        children.push(link.files.view("hook:files".into(), "deploy/compose.yml"));
        let label = self.tr("Vérifier aussi le dépôt", "Also check the repository");
        self.every_field(link, label, children);
        children.push(View::Toggle {
            id: "hook:build".into(),
            label: self
                .tr(
                    "Construire les images du dépôt (--build)",
                    "Build the images of the repository (--build)",
                )
                .into(),
            value: link.build,
        });
        children.push(View::Toggle {
            id: "hook:pull".into(),
            label: self
                .tr(
                    "Télécharger les images à chaque fois (--pull always)",
                    "Download the images every time (--pull always)",
                )
                .into(),
            value: link.pull,
        });
        children.push(caption(self.tr("Fichier .env", ".env file")));
        children.push(View::Select {
            id: "hook:env".into(),
            options: self
                .env_choices()
                .into_iter()
                .map(|e| self.env_label(e).to_owned())
                .collect(),
            selected: Some(self.env_label(link.env).into()),
        });
        children.push(caption(self.tr(
            "Posé à côté du fichier compose sur le serveur, jamais envoyé dans le dépôt.",
            "Put next to the compose file on the server, never sent to the repository.",
        )));
        if link.env == EnvChoice::Write {
            if link.edit {
                children.push(text(
                    self.tr(
                        "Ce texte remplacera tout le .env actuel.",
                        "This text will replace the whole current .env.",
                    ),
                    TextStyle::Warning,
                ));
            }
            children.push(View::Editor {
                id: format!("hook:env-{}", link.editor),
                value: link.env_text.clone(),
                revision: 0,
                line: None,
                language: Language::Env,
                marks: Vec::new(),
            });
        }
    }

    /// La stack en place va changer de dossier : ce qu'elle risque de ne plus trouver.
    fn binds_view(&self, link: &Link, stack: &str) -> Option<View> {
        let Some(binds) = &link.binds else {
            return Some(muted(self.tr(
                "Lecture des dossiers de la stack…",
                "Reading the folders of the stack…",
            )));
        };
        if binds.is_empty() {
            return None;
        }
        let mut children = vec![
            text(
                self.tr(
                    "Cette stack utilise des dossiers du serveur",
                    "This stack uses folders of the server",
                ),
                TextStyle::Strong,
            ),
            text(
                format!(
                    "{} {}/stacks/{stack}. {}",
                    self.tr(
                        "Après le premier déploiement depuis Git, un chemin relatif comme ./data sera cherché à côté du fichier compose du dépôt, dans",
                        "After the first deployment from Git, a relative path such as ./data will be looked for next to the compose file of the repository, in",
                    ),
                    self.hooks.setup.dir.get(),
                    self.tr(
                        "La stack démarrerait donc avec des dossiers vides. Avant de déployer, copiez-y ces dossiers, ou écrivez leur chemin complet dans le fichier compose du dépôt :",
                        "The stack would then start with empty folders. Before deploying, copy these folders there, or write their full path in the compose file of the repository:",
                    )
                ),
                TextStyle::Body,
            ),
        ];
        let lines = binds.iter().take(MAX_BINDS).map(|(source, near)| {
            text(
                if *near {
                    format!(
                        "{source}  ← {}",
                        self.tr("à côté du fichier compose", "next to the compose file")
                    )
                } else {
                    source.clone()
                },
                TextStyle::MonoCaption,
            )
        });
        children.push(View::Lines {
            children: lines.collect(),
        });
        if binds.len() > MAX_BINDS {
            children.push(caption(format!("+ {}", binds.len() - MAX_BINDS)));
        }
        children.push(caption(self.tr(
            "Les volumes Docker, eux, sont gardés.",
            "Docker volumes are kept.",
        )));
        children.push(View::Toggle {
            id: "hook:understood".into(),
            label: self
                .tr("J'en ai tenu compte", "I have taken care of it")
                .into(),
            value: link.understood,
        });
        Some(View::Notice {
            tone: Tone::Warning,
            children,
        })
    }
}
