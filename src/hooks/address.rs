//! Adresses de dépôts : publiques (`https://…`) ou lues avec une clé (`git@…:…`, `ssh://…`).

/// Site qui héberge le dépôt : ses pages de réglages n'ont pas les mêmes mots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Site {
    GitHub,
    GitLab,
    Other,
}

/// Serveur (avec son port) et chemin d'une adresse SSH.
fn ssh_parts(url: &str) -> Option<(&str, &str)> {
    let (place, path) = match url.strip_prefix("ssh://") {
        Some(rest) => rest.split_once('/')?,
        None if url.contains("://") => return None,
        None => url.split_once(':')?,
    };
    let (user, host) = place.split_once('@')?;
    let good = !user.is_empty() && !user.contains(':') && !host.is_empty() && !path.is_empty();
    good.then_some((host, path.trim_start_matches('/')))
}

fn web_parts(url: &str) -> Option<(&str, &str)> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/')?;
    let path = path.trim_end_matches('/');
    (!host.is_empty() && !path.is_empty() && !url.contains('@')).then_some((host, path))
}

pub(super) fn is_ssh(url: &str) -> bool {
    ssh_parts(url).is_some()
}

/// Le récepteur vérifie le reste.
pub(super) fn is_repo(url: &str) -> bool {
    (ssh_parts(url).is_some() || web_parts(url).is_some()) && !url.contains(['?', '#', ' '])
}

/// `https://github.com/moi/site` → `git@github.com:moi/site.git`.
pub(super) fn to_ssh(url: &str) -> Option<String> {
    let (host, path) = web_parts(url)?;
    let host = host.split(':').next()?;
    let path = path.strip_suffix(".git").unwrap_or(path);
    Some(format!("git@{host}:{path}.git"))
}

/// `git@github.com:moi/site.git` → `https://github.com/moi/site`.
pub(super) fn to_https(url: &str) -> Option<String> {
    ssh_parts(url)?;
    Some(format!("https://{}", plain(url)))
}

/// `git@github.com:moi/site.git` ou `https://github.com/moi/site` → `github.com/moi/site`.
pub(super) fn plain(url: &str) -> String {
    let (host, path) = match (ssh_parts(url), web_parts(url)) {
        // Le port de SSH n'est pas celui du site.
        (Some((host, path)), _) => (host.split(':').next().unwrap_or(host), path),
        (None, Some(parts)) => parts,
        (None, None) => return url.to_owned(),
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    format!("{host}/{path}")
}

pub(super) fn site(url: &str) -> Site {
    let plain = plain(url).to_lowercase();
    let host = plain.split(['/', ':']).next().unwrap_or_default();
    if host == "github.com" {
        Site::GitHub
    } else if host.split('.').any(|part| part == "gitlab") {
        Site::GitLab
    } else {
        Site::Other
    }
}

fn page(url: &str, github: &str, gitlab: &str) -> Option<String> {
    let end = match site(url) {
        Site::GitHub => github,
        Site::GitLab => gitlab,
        Site::Other => return None,
    };
    let scheme = if url.starts_with("http://") {
        "http"
    } else {
        "https"
    };
    Some(format!("{scheme}://{}{end}", plain(url)))
}

/// Page où ajouter un webhook.
pub(super) fn webhook_page(url: &str) -> Option<String> {
    page(url, "/settings/hooks/new", "/-/hooks")
}

/// Page où ajouter une clé de déploiement.
pub(super) fn key_page(url: &str) -> Option<String> {
    page(url, "/settings/keys/new", "/-/settings/repository")
}

/// Adresse à appeler pour une stack sans dépôt : son secret est dedans.
pub(super) fn with_key(address: &str, secret: &str) -> String {
    let sep = if address.contains('?') { '&' } else { '?' };
    format!("{address}{sep}key={secret}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_change_from_public_to_private_and_back() {
        for url in [
            "https://github.com/moi/site",
            "https://github.com/moi/site.git",
            "https://github.com/moi/site/",
            "git@github.com:moi/site.git",
            "ssh://git@github.com:22/moi/site.git",
        ] {
            assert!(is_repo(url), "{url}");
            assert_eq!(plain(url), "github.com/moi/site", "{url}");
            assert_eq!(site(url), Site::GitHub);
            let page = "https://github.com/moi/site/settings/hooks/new";
            assert_eq!(webhook_page(url).as_deref(), Some(page));
        }
        let ssh = "git@github.com:moi/site.git";
        assert_eq!(to_ssh("https://github.com/moi/site/").as_deref(), Some(ssh));
        assert_eq!(
            to_https(ssh).as_deref(),
            Some("https://github.com/moi/site")
        );
        assert_eq!((to_ssh(ssh), to_https("https://a/b")), (None, None));
        let lan = "http://gitlab.lan:8080/groupe/sous/site";
        assert_eq!(
            to_ssh(lan).as_deref(),
            Some("git@gitlab.lan:groupe/sous/site.git")
        );
        assert_eq!(
            key_page(lan).as_deref(),
            Some("http://gitlab.lan:8080/groupe/sous/site/-/settings/repository")
        );
        assert_eq!(site("https://git.exemple.fr/gitlab/x"), Site::Other);
        assert_eq!(webhook_page("https://git.exemple.fr/a/b"), None);
        for bad in [
            "",
            "github.com/moi/site",
            "https://moi:mdp@github.com/moi/site",
            "https://github.com",
            "https://github.com/a?b",
            "git@github.com:",
            "ext::sh -c id",
        ] {
            assert!(!is_repo(bad), "{bad}");
        }
    }

    #[test]
    fn the_key_follows_the_argument_of_the_proxy() {
        assert_eq!(with_key("https://a.fr/x", "s"), "https://a.fr/x?key=s");
        assert_eq!(
            with_key("https://a.fr/?app=roselet", "s"),
            "https://a.fr/?app=roselet&key=s"
        );
    }
}
