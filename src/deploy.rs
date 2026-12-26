//! Création d'un conteneur, et remplacement d'un conteneur par un nouveau.
//!
//! Ordre d'un remplacement : le nouveau est créé sous un nom provisoire (une image absente ou
//! un réglage refusé se voient avant toute coupure), l'ancien est arrêté puis mis de côté, le
//! nouveau prend son nom et démarre, et l'ancien n'est supprimé qu'une fois le nouveau encore
//! en marche après quelques secondes. Tout refus de Docker en route remet l'ancien en place.

use serde_json::Value;
use sshrust_plugin_sdk::api::{ButtonStyle, Icon, Request, TextStyle, Tone, View};
use sshrust_plugin_sdk::view::{row, text};

use crate::form::{Form, Plan, with_tag};
use crate::pull::Pull;
use crate::{DockerPlugin, Tab, action, caption, daemon_message, is_safe_name, short};

pub const TIMER: &str = "deploy";
/// Secondes laissées au nouveau conteneur avant de vérifier qu'il tourne toujours.
const SETTLE: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Pull,
    Create,
    Connect,
    Stop,
    SetAside,
    TakeName,
    Start,
    Check,
    RemoveOld,
    // Retour en arrière.
    DropNew,
    NameBack,
    StartOld,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// Image absente du serveur : rien n'a été touché.
    NoImage,
    /// Refusé, et tout est comme avant.
    Undone,
    /// Interrompu ou retour en arrière incomplet : à regarder à la main.
    Broken,
}

#[derive(Debug)]
pub struct Deploy {
    host: u64,
    plan: Plan,
    step: Step,
    /// Demande dont la réponse est attendue.
    waiting: String,
    /// Téléchargement de l'image manquante.
    pull: Option<Pull>,
    new_id: String,
    connected: usize,
    /// Ce qui a été fait à l'ancien.
    stopped: bool,
    set_aside: bool,
    failure: Option<String>,
    undo_errors: Vec<String>,
    end: Option<End>,
}

impl Deploy {
    pub fn is_running(&self) -> bool {
        self.end.is_none()
    }

    /// Conteneur touché par l'opération.
    pub fn holds(&self, id: &str) -> bool {
        self.is_running()
            && (self.new_id == id || self.plan.old.as_ref().is_some_and(|o| o.id == id))
    }

    /// Nom provisoire, de l'ancien ou du nouveau.
    fn side_name(&self, word: &str) -> String {
        self.plan.old.as_ref().map_or_else(String::new, |old| {
            format!(
                "{}-{word}-{}",
                old.name,
                &short(&old.id)[..short(&old.id).len().min(6)]
            )
        })
    }

    /// Étape après `step` quand elle a réussi ; `None` = terminé.
    fn after(&self, step: Step) -> Option<Step> {
        let old = self.plan.old.as_ref();
        Some(match step {
            Step::Pull => Step::Create,
            Step::Create | Step::Connect if self.connected < self.plan.others.len() => {
                Step::Connect
            }
            Step::Create | Step::Connect => match old {
                None => Step::Start,
                Some(old) if old.running => Step::Stop,
                Some(_) => Step::SetAside,
            },
            Step::Stop => Step::SetAside,
            Step::SetAside => Step::TakeName,
            // Un conteneur arrêté reste arrêté après avoir été recréé.
            Step::TakeName if old.is_some_and(|o| !o.running) => Step::RemoveOld,
            Step::TakeName => Step::Start,
            Step::Start if old.is_some() => Step::Check,
            Step::Check => Step::RemoveOld,
            Step::Start | Step::RemoveOld => return None,
            Step::DropNew if self.set_aside => Step::NameBack,
            Step::DropNew | Step::NameBack if self.stopped => Step::StartOld,
            Step::DropNew | Step::NameBack | Step::StartOld => return None,
        })
    }

    fn undoing(&self) -> bool {
        self.failure.is_some()
    }
}

impl DockerPlugin {
    /// Le conteneur attend la fin d'une action ou d'un remplacement.
    pub(crate) fn is_busy(&self, id: &str) -> bool {
        self.list.is_busy(id) || self.deploy.as_ref().is_some_and(|d| d.holds(id))
    }

    pub(crate) fn new_form(&mut self) -> Vec<Request> {
        self.list.hide();
        self.form = Some(Form::new(self.english));
        self.call("form-networks", "GET", "/networks".into())
            .into_iter()
            .collect()
    }

    pub(crate) fn submit_form(&mut self) -> Vec<Request> {
        if self.deploy.as_ref().is_some_and(Deploy::is_running) {
            return Vec::new();
        }
        let (Some(form), Some(host)) = (&mut self.form, self.host) else {
            return Vec::new();
        };
        let plan = match form.plan() {
            Ok(plan) => plan,
            Err(errors) => {
                form.errors = errors;
                return Vec::new();
            }
        };
        form.errors.clear();
        // Masqué pendant l'opération : il reviendra tel quel après un échec.
        form.park();
        self.deploy = Some(Deploy {
            host,
            plan,
            step: Step::Create,
            waiting: String::new(),
            pull: None,
            new_id: String::new(),
            connected: 0,
            stopped: false,
            set_aside: false,
            failure: None,
            undo_errors: Vec::new(),
            end: None,
        });
        self.send(Step::Create)
    }

    /// Télécharge l'image manquante, puis reprend.
    pub(crate) fn pull_missing(&mut self) -> Vec<Request> {
        match &mut self.deploy {
            Some(deploy) if deploy.end == Some(End::NoImage) => {
                deploy.end = None;
                deploy.failure = None;
                self.send(Step::Pull)
            }
            _ => Vec::new(),
        }
    }

    pub(crate) fn deploy_pull(&mut self, id: &str, data: &str) -> bool {
        let pull = self.deploy.as_mut().and_then(|d| d.pull.as_mut());
        match pull.filter(|p| p.id == id) {
            Some(pull) => {
                pull.feed(data);
                true
            }
            None => false,
        }
    }

    pub(crate) fn cancel_deploy_pull(&mut self) -> Vec<Request> {
        let pull = self.deploy.as_mut().and_then(|d| d.pull.as_mut());
        pull.map(Pull::cancel).into_iter().collect()
    }

    /// Fin du téléchargement ; `None` = pas pour lui.
    pub(crate) fn deploy_pull_ended(
        &mut self,
        id: &str,
        error: Option<&str>,
    ) -> Option<Vec<Request>> {
        let english = self.english;
        let deploy = self.deploy.as_mut()?;
        deploy.pull.as_ref().filter(|p| p.id == id)?;
        let result = deploy.pull.take()?.end(error, english);
        match result {
            Ok(()) => Some(self.go_on(Step::Pull)),
            Err(reason) => {
                deploy.failure = Some(reason);
                deploy.end = Some(End::NoImage);
                Some(Vec::new())
            }
        }
    }

    pub(crate) fn close_deploy(&mut self) {
        match self.deploy.as_ref().map(|d| d.end) {
            None | Some(None) => return,
            // On ne sait plus où en est l'ancien conteneur : le formulaire ne vaut plus rien.
            Some(Some(End::Broken)) => self.form = None,
            Some(Some(_)) => {}
        }
        self.deploy = None;
    }

    fn send(&mut self, step: Step) -> Vec<Request> {
        let id = self.next_id("deploy");
        let Some(deploy) = &mut self.deploy else {
            return Vec::new();
        };
        deploy.step = step;
        deploy.waiting = id.clone();
        if step == Step::Check {
            return vec![Request::Timer {
                id: TIMER.into(),
                seconds: SETTLE,
            }];
        }
        if step == Step::Pull {
            let pull = Pull::new(&deploy.plan.image, deploy.host, id);
            let request = pull.request();
            deploy.pull = Some(pull);
            return vec![request];
        }
        let new = &deploy.new_id;
        let old = deploy.plan.old.as_ref().map_or("", |o| o.id.as_str());
        let mut body = None;
        let (method, path) = match step {
            Step::Create => {
                body = Some(deploy.plan.body.to_string());
                let name = match &deploy.plan.old {
                    Some(_) => deploy.side_name("new"),
                    None => deploy.plan.name.clone(),
                };
                ("POST", format!("/containers/create?name={name}"))
            }
            Step::Connect => {
                let (network, settings) = &deploy.plan.others[deploy.connected];
                body = Some(
                    serde_json::json!({"Container": new, "EndpointConfig": settings}).to_string(),
                );
                ("POST", format!("/networks/{network}/connect"))
            }
            Step::Stop => ("POST", format!("/containers/{old}/stop")),
            Step::SetAside => (
                "POST",
                format!("/containers/{old}/rename?name={}", deploy.side_name("old")),
            ),
            Step::TakeName => (
                "POST",
                format!("/containers/{new}/rename?name={}", deploy.plan.name),
            ),
            Step::Start => ("POST", format!("/containers/{new}/start")),
            Step::Check | Step::Pull => unreachable!("minuterie et flux"),
            Step::RemoveOld => ("DELETE", format!("/containers/{old}")),
            Step::DropNew => ("DELETE", format!("/containers/{new}?force=1")),
            Step::NameBack => {
                let name = deploy.plan.old.as_ref().map_or("", |o| o.name.as_str());
                ("POST", format!("/containers/{old}/rename?name={name}"))
            }
            Step::StartOld => ("POST", format!("/containers/{old}/start")),
        };
        vec![Request::Docker {
            id,
            host: deploy.host,
            method: method.into(),
            path,
            body,
        }]
    }

    /// Quelques secondes après le démarrage : le nouveau conteneur est-il toujours là ?
    pub(crate) fn check_deploy(&mut self) -> Vec<Request> {
        let Some(deploy) = &self.deploy else {
            return Vec::new();
        };
        if deploy.step != Step::Check || !deploy.is_running() {
            return Vec::new();
        }
        vec![Request::Docker {
            id: deploy.waiting.clone(),
            host: deploy.host,
            method: "GET".into(),
            path: format!("/containers/{}/json", deploy.new_id),
            body: None,
        }]
    }

    /// Réponse à l'étape en cours ; `None` = pas pour elle.
    pub(crate) fn deploy_reply(
        &mut self,
        id: &str,
        reply: Result<(u16, &str), &str>,
    ) -> Option<Vec<Request>> {
        let english = self.english;
        let deploy = self.deploy.as_mut()?;
        if deploy.waiting != id || !deploy.is_running() {
            return None;
        }
        deploy.waiting.clear();
        let step = deploy.step;
        let (code, body) = match reply {
            Ok(reply) => reply,
            // Plus de réponse de Docker : on ne sait pas si l'étape a eu lieu, et insister
            // redemanderait un mot de passe. L'état est décrit, rien d'autre n'est tenté.
            Err(error) => {
                deploy.failure.get_or_insert_with(|| error.to_owned());
                deploy.end = Some(End::Broken);
                return Some(Vec::new());
            }
        };
        let failure = match (code, step) {
            (200..=299 | 304, Step::Check) => stopped_early(body, english),
            (200..=299, Step::Create) => {
                let json: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                let new = json["Id"].as_str().unwrap_or_default();
                if is_safe_name(new) {
                    deploy.new_id = new.to_owned();
                    None
                } else {
                    Some("?".to_owned())
                }
            }
            (200..=299 | 304, _) => None,
            // Déjà parti : c'est ce qu'on voulait.
            (404, Step::DropNew | Step::RemoveOld) => None,
            _ => Some(format!("HTTP {code} : {}", daemon_message(body))),
        };
        let Some(failure) = failure else {
            match step {
                Step::Connect => deploy.connected += 1,
                Step::Stop => deploy.stopped = true,
                Step::SetAside => deploy.set_aside = true,
                _ => {}
            }
            return Some(self.go_on(step));
        };
        if deploy.undoing() {
            // Le retour en arrière va au bout même si une de ses étapes échoue.
            deploy.undo_errors.push(failure);
            return Some(self.go_on(step));
        }
        match step {
            Step::Create => {
                deploy.failure = Some(failure);
                // Seule une image manquante donne 404 à la création (réseaux : au démarrage).
                deploy.end = Some(match code {
                    404 if body.to_lowercase().contains("image") => End::NoImage,
                    _ => End::Undone,
                });
                Some(Vec::new())
            }
            // Le nouveau tourne : l'ancien reste seulement de côté.
            Step::RemoveOld => {
                let kept = deploy.side_name("old");
                let requests = self.finish();
                self.error = Some(format!(
                    "{} {kept} : {failure}",
                    self.tr(
                        "Le nouveau conteneur est en place, mais l'ancien n'a pas pu être supprimé.",
                        "The new container is in place, but the old one could not be removed."
                    )
                ));
                self.keep_error = true;
                Some(requests)
            }
            _ => {
                deploy.failure = Some(failure);
                Some(self.send(Step::DropNew))
            }
        }
    }

    fn go_on(&mut self, step: Step) -> Vec<Request> {
        let Some(deploy) = &mut self.deploy else {
            return Vec::new();
        };
        match deploy.after(step) {
            Some(next) => self.send(next),
            None if deploy.undoing() => {
                deploy.end = Some(if deploy.undo_errors.is_empty() {
                    End::Undone
                } else {
                    End::Broken
                });
                if self.tab == Tab::Containers && self.host == Some(deploy.host) {
                    self.refresh()
                } else {
                    Vec::new()
                }
            }
            None => self.finish(),
        }
    }

    /// Réussi : la fiche du nouveau conteneur s'ouvre.
    fn finish(&mut self) -> Vec<Request> {
        let Some(deploy) = self.deploy.take() else {
            return Vec::new();
        };
        let recreated = deploy.plan.old.is_some();
        self.notice = Some(
            if recreated {
                self.tr("Conteneur recréé.", "Container recreated.")
            } else {
                self.tr("Conteneur créé.", "Container created.")
            }
            .into(),
        );
        if self.host != Some(deploy.host) {
            return Vec::new();
        }
        self.form = None;
        self.error = None;
        if self.tab != Tab::Containers {
            return Vec::new();
        }
        let mut requests = self.open_container(deploy.new_id);
        requests.extend(self.refresh());
        requests
    }

    pub(crate) fn deploy_view(&self, deploy: &Deploy) -> View {
        let name = &deploy.plan.name;
        if let Some(pull) = &deploy.pull {
            return pull.view(self.english, "deploy-pull-cancel");
        }
        let Some(end) = deploy.end else {
            let doing = match deploy.step {
                Step::Pull => self.tr("Téléchargement de l'image…", "Downloading the image…"),
                Step::Create => self.tr("Création…", "Creating…"),
                Step::Connect => self.tr("Connexion aux réseaux…", "Joining the networks…"),
                Step::Stop => self.tr(
                    "Arrêt de l'ancien conteneur (10 secondes ou plus)…",
                    "Stopping the old container (10 seconds or more)…",
                ),
                Step::SetAside | Step::TakeName => {
                    self.tr("Échange des deux conteneurs…", "Swapping the containers…")
                }
                Step::Start => self.tr("Démarrage…", "Starting…"),
                Step::Check => self.tr(
                    "Démarré : vérification qu'il tient quelques secondes…",
                    "Started: checking that it stays up for a few seconds…",
                ),
                Step::RemoveOld => self.tr(
                    "Suppression de l'ancien conteneur…",
                    "Removing the old container…",
                ),
                Step::DropNew | Step::NameBack | Step::StartOld => self.tr(
                    "Échec : l'ancien conteneur est remis en place…",
                    "Failed: putting the old container back…",
                ),
            };
            return View::Notice {
                tone: if deploy.undoing() {
                    Tone::Warning
                } else {
                    Tone::Info
                },
                children: vec![
                    text(name.clone(), TextStyle::Strong),
                    text(doing, TextStyle::Body),
                ],
            };
        };
        let mut children = Vec::new();
        let failure = deploy.failure.clone().unwrap_or_default();
        let mut buttons = Vec::new();
        let tone = match end {
            End::NoImage => {
                children.push(text(
                    format!(
                        "{} {}",
                        self.tr("Image absente du serveur :", "Image not on the server:"),
                        with_tag(&deploy.plan.image)
                    ),
                    TextStyle::Strong,
                ));
                children.push(caption(failure));
                children.push(caption(
                    self.tr("Rien n'a été modifié.", "Nothing was changed."),
                ));
                buttons.push(action(
                    "deploy-pull",
                    Icon::Download,
                    self.tr("Télécharger puis continuer", "Download, then go on"),
                    ButtonStyle::Primary,
                    false,
                ));
                Tone::Warning
            }
            End::Undone => {
                children.push(text(
                    match (&deploy.plan.old, deploy.new_id.is_empty()) {
                        (Some(_), false) => self.tr(
                            "Le nouveau conteneur n'a pas pu démarrer : l'ancien est remis en place.",
                            "The new container could not start: the old one is back in place.",
                        ),
                        (Some(_), true) => self.tr(
                            "Docker a refusé la création : l'ancien conteneur n'a pas été touché.",
                            "Docker refused the creation: the old container was not touched.",
                        ),
                        (None, _) => self.tr(
                            "Le conteneur n'a pas pu être créé.",
                            "The container could not be created.",
                        ),
                    },
                    TextStyle::Strong,
                ));
                children.push(text(failure, TextStyle::Error));
                Tone::Error
            }
            End::Broken => {
                children.push(text(
                    self.tr(
                        "Opération interrompue : regardez la liste des conteneurs.",
                        "Interrupted: check the container list.",
                    ),
                    TextStyle::Strong,
                ));
                children.push(text(failure, TextStyle::Error));
                for error in &deploy.undo_errors {
                    children.push(text(error.clone(), TextStyle::Error));
                }
                if let Some(old) = &deploy.plan.old {
                    children.push(text(
                        format!(
                            "{} « {} » {} « {} » ; {} « {} ».",
                            self.tr("L'ancien conteneur s'appelle", "The old container is named"),
                            old.name,
                            self.tr("ou", "or"),
                            deploy.side_name("old"),
                            self.tr("le nouveau peut s'appeler", "the new one may be named"),
                            deploy.side_name("new"),
                        ),
                        TextStyle::Body,
                    ));
                }
                Tone::Error
            }
        };
        let back = self.form.is_some() && !matches!(end, End::Broken);
        buttons.push(action(
            "deploy-close",
            if back { Icon::Back } else { Icon::Close },
            if back {
                self.tr("Revenir au formulaire", "Back to the form")
            } else {
                self.tr("Fermer", "Close")
            },
            ButtonStyle::Secondary,
            false,
        ));
        children.push(row(buttons));
        View::Notice { tone, children }
    }
}

/// Raison pour laquelle un conteneur tout juste démarré ne tient pas. Fini avec le code 0 :
/// une tâche courte, tout va bien.
fn stopped_early(body: &str, english: bool) -> Option<String> {
    let json: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let state = &json["State"];
    let code = state["ExitCode"].as_i64().unwrap_or(0);
    let restarting = state["Restarting"].as_bool() == Some(true);
    if !restarting && (state["Running"].as_bool() == Some(true) || code == 0) {
        return None;
    }
    let reason = state["Error"].as_str().unwrap_or_default();
    Some(if english {
        format!("It stopped right after starting (code {code}). {reason}")
    } else {
        format!("Il s'est arrêté juste après son démarrage (code {code}). {reason}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::containers::tests::{calls, click, container, opened, page, reply, timer, ui};
    use crate::form::tests::{image, inspect};
    use serde_json::json;
    use sshrust_plugin_sdk::Plugin;
    use sshrust_plugin_sdk::api::{Event, Response, UiEvent};

    const OLD: &str = "aaaaaaaaaaaa1111";

    /// Fiche ouverte puis « Modifier et recréer » rempli.
    fn editing(running: bool) -> DockerPlugin {
        let state = if running { "running" } else { "exited" };
        let (mut plugin, _) = opened(&json!([container(OLD, "web", state, "", "shop")]));
        ui(
            &mut plugin,
            UiEvent::Row {
                id: "group:shop".into(),
                row: OLD.into(),
            },
        );
        let asked = calls(&click(&mut plugin, "edit"));
        assert_eq!(asked[0].1, format!("GET /containers/{OLD}/json"));
        let mut state = inspect();
        state["State"]["Running"] = json!(running);
        let next = calls(&reply(&mut plugin, &asked[0].0, 200, &state.to_string()));
        assert_eq!(next[0].1, "GET /images/sha256:0123/json");
        let shown = reply(&mut plugin, &next[0].0, 200, &image().to_string());
        assert!(page(&shown).contains("Modifier et recréer web"));
        plugin
    }

    /// Joue Docker jusqu'au bout. `fails` = début de la demande refusée (code, corps).
    fn play(
        plugin: &mut DockerPlugin,
        mut last: Response,
        fails: Option<(&str, u16, &str)>,
    ) -> (Vec<String>, Response) {
        let mut asked = Vec::new();
        loop {
            if timer(&last).is_some() && plugin.deploy.as_ref().is_some_and(Deploy::is_running) {
                last = plugin.handle(Event::Timer { id: TIMER.into() });
            }
            if !plugin.deploy.as_ref().is_some_and(Deploy::is_running) {
                return (asked, last);
            }
            let (id, call) = calls(&last).remove(0);
            asked.push(call.replace(OLD, "OLD"));
            let refused = fails.filter(|(start, ..)| asked.last().unwrap().starts_with(start));
            last = match refused {
                Some((_, code, body)) => reply(plugin, &id, code, body),
                None if call.contains("/create") => reply(plugin, &id, 201, r#"{"Id":"new1"}"#),
                None if call.starts_with("GET") => {
                    reply(plugin, &id, 200, r#"{"State":{"Running":true}}"#)
                }
                None => reply(plugin, &id, 204, ""),
            };
        }
    }

    const DONE: [&str; 9] = [
        "POST /containers/create?name=web-new-aaaaaa",
        "POST /networks/net2/connect",
        "POST /containers/OLD/stop",
        "POST /containers/OLD/rename?name=web-old-aaaaaa",
        "POST /containers/new1/rename?name=web",
        "POST /containers/new1/start",
        "GET /containers/new1/json",
        "DELETE /containers/OLD",
        "",
    ];

    #[test]
    fn a_container_is_replaced_and_the_old_one_removed_last() {
        let mut plugin = editing(true);
        let first = click(&mut plugin, "form-ok");
        assert!(plugin.is_busy(OLD));
        let (asked, end) = play(&mut plugin, first, None);
        assert_eq!(asked, DONE[..8]);
        assert!(plugin.deploy.is_none() && plugin.form.is_none());
        assert_eq!(plugin.detail.as_ref().unwrap().id, "new1");
        assert!(page(&end).contains("Conteneur recréé."));

        // Arrêté avant : il n'est ni arrêté, ni démarré.
        let mut plugin = editing(false);
        let first = click(&mut plugin, "form-ok");
        let (asked, _) = play(&mut plugin, first, None);
        assert_eq!(asked, [DONE[0], DONE[1], DONE[3], DONE[4], DONE[7]]);
    }

    #[test]
    fn any_refusal_puts_the_old_container_back() {
        let dead = r#"{"State":{"Running":false,"ExitCode":1}}"#;
        let undo = [
            "DELETE /containers/new1?force=1",
            "POST /containers/OLD/rename?name=web",
            "POST /containers/OLD/start",
        ];
        for (fails, code, body, done, undone) in [
            (DONE[1], 500, "{}", 2, vec![undo[0]]),
            (DONE[3], 409, "{}", 4, vec![undo[0], undo[2]]),
            (
                DONE[5],
                500,
                r#"{"message":"port is taken"}"#,
                6,
                undo.to_vec(),
            ),
            (DONE[6], 200, dead, 7, undo.to_vec()),
        ] {
            let mut plugin = editing(true);
            let first = click(&mut plugin, "form-ok");
            let (asked, end) = play(&mut plugin, first, Some((fails, code, body)));
            assert_eq!(asked[..done], DONE[..done], "{fails}");
            assert_eq!(asked[done..], undone, "{fails}");
            let text = page(&end);
            assert!(text.contains("l'ancien est remis en place"), "{text}");
            assert!(code != 500 || body == "{}" || text.contains("port is taken"));
            assert!(!text.contains("form-ok"), "l'échec s'affiche seul");
            let back = page(&click(&mut plugin, "deploy-close"));
            assert!(back.contains("form-ok"), "le formulaire revient");
            assert!(!plugin.is_busy(OLD));
        }
    }

    #[test]
    fn a_lost_connection_stops_everything_and_says_where_things_are() {
        let mut plugin = editing(true);
        let mut last = click(&mut plugin, "form-ok");
        for body in [r#"{"Id":"new1"}"#, "", ""] {
            let id = calls(&last)[0].0.clone();
            last = reply(&mut plugin, &id, 200, body);
        }
        let lost = plugin.handle(Event::DockerEnd {
            id: calls(&last)[0].0.clone(),
            error: Some("connection lost".into()),
        });
        assert!(lost.requests.is_empty(), "rien n'est retenté");
        let text = page(&lost);
        assert!(text.contains("web-old-aaaaaa") && text.contains("connection lost"));
    }

    /// Joue le téléchargement demandé par `asked` jusqu'à sa fin.
    fn pulled(plugin: &mut DockerPlugin, asked: &Response, data: &str) -> Response {
        let Some(Request::DockerStream { id, path, post, .. }) = asked.requests.first() else {
            panic!("{:?}", asked.requests);
        };
        assert!(*post && path == "/images/create?fromImage=nginx:latest");
        let progress = plugin.handle(Event::DockerData {
            id: id.clone(),
            data: data.into(),
        });
        assert!(page(&progress).contains("deploy-pull-cancel"));
        plugin.handle(Event::DockerEnd {
            id: id.clone(),
            error: None,
        })
    }

    #[test]
    fn a_missing_image_is_downloaded_only_on_request() {
        let mut plugin = editing(true);
        ui(
            &mut plugin,
            UiEvent::Input {
                id: "form:image".into(),
                value: "nginx".into(),
            },
        );
        let first = click(&mut plugin, "form-ok");
        let missing = Some((DONE[0], 404, r#"{"message":"No such image: nginx:latest"}"#));
        let (asked, end) = play(&mut plugin, first, missing);
        assert_eq!(asked, [DONE[0]], "l'ancien n'est pas touché");
        assert!(page(&end).contains("Télécharger puis continuer"));

        // Un téléchargement raté répond quand même 200.
        let pull = click(&mut plugin, "deploy-pull");
        let failed = pulled(
            &mut plugin,
            &pull,
            "{\"status\":\"x\"}\n{\"error\":\"denied\"}\n",
        );
        assert!(calls(&failed).is_empty() && page(&failed).contains("denied"));
        let pull = click(&mut plugin, "deploy-pull");
        let next = pulled(&mut plugin, &pull, "{\"status\":\"done\"}\n");
        let (asked, _) = play(&mut plugin, next, None);
        assert_eq!(asked, DONE[..8]);
    }

    #[test]
    fn a_new_container_is_created_then_opened() {
        let (mut plugin, _) = opened(&json!([]));
        let new = calls(&click(&mut plugin, "new"));
        assert_eq!(new[0].1, "GET /networks");
        let nets = r#"[{"Id":"n1","Name":"bridge"},{"Id":"n2","Name":"app"}]"#;
        assert!(page(&reply(&mut plugin, &new[0].0, 200, nets)).contains("\"app\""));
        // Rien ne part tant qu'un champ est faux.
        let wrong = click(&mut plugin, "form-ok");
        assert!(calls(&wrong).is_empty() && page(&wrong).contains("Nom : lettres"));
        for (id, value) in [("form:name", "site"), ("form:image", "nginx:1.27")] {
            ui(
                &mut plugin,
                UiEvent::Input {
                    id: id.into(),
                    value: value.into(),
                },
            );
        }
        let first = click(&mut plugin, "form-ok");
        let (asked, end) = play(&mut plugin, first, None);
        assert_eq!(
            asked,
            [
                "POST /containers/create?name=site",
                "POST /containers/new1/start"
            ]
        );
        assert!(page(&end).contains("Conteneur créé."));
    }
}
