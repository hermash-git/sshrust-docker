//! Webhooks `push` de GitHub (et de Gitea ou Forgejo, qui envoient les mêmes en-têtes) et de
//! GitLab, qui envoie le secret lui-même.

use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use sha2::Sha256;

use crate::hooks::Hook;

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

/// Empreinte de l'en-tête `X-Hub-Signature-256: sha256=…`.
pub fn parse(header: &str) -> Option<Vec<u8>> {
    unhex(header.trim().strip_prefix("sha256=")?)
}

/// Stack dont le secret a signé ce corps. Une seule adresse sert donc pour toutes, quel que
/// soit le chemin ou l'argument ajouté par un proxy.
pub fn signer<'a>(hooks: &'a [Hook], signature: &[u8], body: &[u8]) -> Option<&'a Hook> {
    hooks.iter().find(|hook| {
        // Un secret vide signerait n'importe quoi.
        !hook.secret.is_empty()
            && Hmac::<Sha256>::new_from_slice(hook.secret.as_bytes()).is_ok_and(|mut mac| {
                mac.update(body);
                mac.verify_slice(signature).is_ok()
            })
    })
}

/// Stack qui a ce secret, donné tel quel par l'appelant. La comparaison passe par la même
/// vérification que les signatures : sa durée ne dit rien du secret.
pub fn owner<'a>(hooks: &'a [Hook], token: &str) -> Option<&'a Hook> {
    hooks.iter().find(|hook| {
        let mac = || Hmac::<Sha256>::new_from_slice(hook.secret.as_bytes()).ok();
        !hook.secret.is_empty()
            && mac().zip(mac()).is_some_and(|(mut given, mut wanted)| {
                given.update(token.as_bytes());
                wanted.update(hook.secret.as_bytes());
                given.verify(&wanted.finalize().into_bytes()).is_ok()
            })
    })
}

#[derive(Deserialize)]
struct Push {
    #[serde(rename = "ref")]
    reference: String,
    #[serde(default)]
    deleted: bool,
}

/// Branche poussée ; `None` : étiquette, branche supprimée ou corps inconnu. GitHub envoie du
/// JSON ou, par défaut, un formulaire dont le champ `payload` est ce JSON.
pub fn pushed_branch(body: &[u8]) -> Option<String> {
    let push: Push = serde_json::from_slice(body).ok().or_else(|| {
        let (_, payload) = form_urlencoded::parse(body).find(|(name, _)| name == "payload")?;
        serde_json::from_str(&payload).ok()
    })?;
    let branch = push.reference.strip_prefix("refs/heads/")?;
    (!push.deleted).then(|| branch.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hook(project: &str, secret: &str) -> Hook {
        Hook {
            project: project.into(),
            repo: "https://example.org/a/b".into(),
            branch: "main".into(),
            files: Vec::new(),
            every: 0,
            build: false,
            pull: false,
            images: false,
            secret: secret.into(),
        }
    }

    #[test]
    fn the_example_of_github_is_accepted() {
        // docs.github.com, « Testing the webhook payload validation ».
        let hooks = [
            hook("other", "x"),
            hook("web", "It's a Secret to Everybody"),
        ];
        let good = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        let signature = parse(good).unwrap();
        let found = signer(&hooks, &signature, b"Hello, World!").unwrap();
        assert_eq!(found.project, "web");
        assert!(signer(&hooks, &signature, b"Hello, World?").is_none());
        assert!(signer(&[hook("web", "")], &signature, b"Hello, World!").is_none());
        for bad in ["", "sha256=", "sha1=75", &good[..70], "sha256=é"] {
            assert!(parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_plain_secret_finds_its_stack() {
        let hooks = [hook("empty", ""), hook("web", "abc")];
        assert_eq!(owner(&hooks, "abc").unwrap().project, "web");
        for bad in ["", "ab", "abcd", "ABC"] {
            assert!(owner(&hooks, bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn only_a_pushed_branch_counts() {
        let branch = |body: &str| pushed_branch(body.as_bytes());
        assert_eq!(
            branch(r#"{"ref":"refs/heads/release/1","deleted":false}"#).as_deref(),
            Some("release/1")
        );
        assert_eq!(
            branch("payload=%7B%22ref%22%3A%22refs%2Fheads%2Fmain%22%7D").as_deref(),
            Some("main")
        );
        for other in [
            r#"{"ref":"refs/tags/v1"}"#,
            r#"{"ref":"refs/heads/main","deleted":true}"#,
            r#"{"zen":"…"}"#,
            "autre=1",
            "",
        ] {
            assert_eq!(branch(other), None, "{other}");
        }
    }
}
