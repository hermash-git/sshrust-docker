//! Vérification d'un fichier compose et d'un `.env` pendant la frappe, sans le serveur :
//! réseaux et volumes non définis, base de données ouverte à tous, image sans version,
//! variables manquantes, clés en double. Quand la correction est sûre, elle est proposée.
//!
//! Ce n'est pas un lecteur YAML complet : seules les formes courantes sont comprises, le reste
//! est ignoré. `docker compose config`, lancé sur le serveur, reste le juge.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use roselet_plugin_sdk::api::Tone;

/// Ports de bases de données et de services sans protection par défaut.
const PRIVATE_PORTS: [u16; 13] = [
    1433, 2375, 2379, 3306, 5432, 5984, 6379, 8086, 9042, 9200, 11211, 27017, 28015,
];

/// Problèmes d'une même sorte au plus : la vérification tourne à chaque frappe, et le calcul
/// d'un plugin est compté par Roselet.
const MAX_EACH: usize = 50;

/// Correction proposée.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fix {
    /// Remplace un morceau d'une ligne (à partir de 1, octets).
    Replace {
        line: usize,
        range: Range<usize>,
        with: String,
    },
    /// Ajoute `name` à la section `networks` ou `volumes`.
    Define { section: &'static str, name: String },
    /// Ajoute `name=` au `.env`.
    Variable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub tone: Tone,
    /// À partir de 1 ; 0 = pas de ligne précise.
    pub line: usize,
    pub title: String,
    pub detail: String,
    /// Correction et texte de son bouton.
    pub fix: Option<(Fix, String)>,
}

/// Usage d'une variable `${NOM}` dans le fichier compose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Variable {
    pub name: String,
    pub line: usize,
    /// Une valeur par défaut est donnée (`${NOM:-valeur}`).
    pub default: bool,
}

/// Valeur lue dans le fichier : son chemin de clés, sa ligne et sa place.
struct Item {
    /// Clés parentes puis la clé ; un élément de liste a le chemin de sa liste.
    path: Vec<String>,
    line: usize,
    /// Morceau du texte de la ligne, guillemets compris.
    range: Range<usize>,
    value: String,
    /// `- valeur` ou `[valeur, …]`.
    listed: bool,
}

/// Fin d'une ligne avant son commentaire.
fn code_end(line: &str) -> usize {
    let bytes = line.as_bytes();
    let mut quote = None;
    for (i, &b) in bytes.iter().enumerate() {
        match (quote, b) {
            (Some(q), b) if b == q => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') if i == 0 || !bytes[i - 1].is_ascii_alphanumeric() => {
                quote = Some(b);
            }
            (None, b'#') if i == 0 || bytes[i - 1].is_ascii_whitespace() => return i,
            _ => {}
        }
    }
    line.len()
}

/// Place du `:` qui finit une clé, hors guillemets.
fn colon(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut quote = None;
    for (i, &b) in bytes.iter().enumerate() {
        match (quote, b) {
            (Some(q), b) if b == q => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') if i == 0 => quote = Some(b),
            (None, b'[' | b'{') if i == 0 => return None,
            (None, b':') if matches!(bytes.get(i + 1), None | Some(b' ' | b'\t')) => {
                return Some(i);
            }
            _ => {}
        }
    }
    None
}

fn unquote(text: &str) -> &str {
    let text = text.trim();
    for quote in ['"', '\''] {
        if let Some(inside) = text.strip_prefix(quote).and_then(|t| t.strip_suffix(quote)) {
            return inside;
        }
    }
    text
}

struct Read {
    items: Vec<Item>,
    /// Clés données deux fois au même endroit : (ligne, clé).
    twice: Vec<(usize, String)>,
    /// Lignes indentées avec une tabulation.
    tabs: Vec<(usize, Range<usize>)>,
}

fn read(text: &str) -> Read {
    let mut out = Read {
        items: Vec::new(),
        twice: Vec::new(),
        tabs: Vec::new(),
    };
    // Clés ouvertes : (indentation, nom, numéro propre à cette clé).
    let mut open: Vec<(usize, String, usize)> = Vec::new();
    let mut seen: BTreeSet<(usize, usize, String)> = BTreeSet::new();
    // Bloc de texte (`|`, `>`) en cours : indentation de sa clé.
    let mut block: Option<usize> = None;
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let content = line.trim_start_matches([' ', '\t']);
        let start = line.len() - content.len();
        if content.is_empty() {
            continue;
        }
        if let Some(indent) = block {
            if start > indent {
                continue;
            }
            block = None;
        }
        let end = code_end(line);
        if end <= start || content.starts_with("---") || content.starts_with('%') {
            continue;
        }
        if line[..start].contains('\t') {
            out.tabs.push((number, 0..start));
            continue;
        }
        let (mut at, mut listed) = (start, false);
        // `- ` ouvre un élément de liste ; une clé derrière lui est à l'intérieur.
        while line[at..end].starts_with("- ") || &line[at..end] == "-" {
            open.retain(|(indent, name, _)| *indent < at || (*indent == at && name != "-"));
            listed = true;
            open.push((at, "-".into(), number));
            at += 1;
            at += line[at..end].len() - line[at..end].trim_start().len();
            if at >= end {
                break;
            }
        }
        if !listed {
            open.retain(|(indent, ..)| *indent < start);
        }
        let rest = &line[at..end];
        let keys = |open: &[(usize, String, usize)]| {
            open.iter()
                .filter(|(_, name, _)| name != "-")
                .map(|(_, name, _)| name.clone())
                .collect::<Vec<_>>()
        };
        let (value_at, path, listed) = match colon(rest) {
            Some(colon) => {
                let key = unquote(&rest[..colon]).to_owned();
                let parent = open.last().map_or(0, |(_, _, id)| *id);
                if key != "<<" && !seen.insert((parent, at, key.clone())) {
                    out.twice.push((number, key.clone()));
                }
                open.push((at, key, number));
                (at + colon + 1, keys(&open), false)
            }
            None => (at, keys(&open), listed),
        };
        let raw = &line[value_at..end];
        let from = value_at + (raw.len() - raw.trim_start().len());
        let range = from..from + raw.trim().len();
        let value = &line[range.clone()];
        if value.starts_with(['|', '>']) {
            block = Some(start);
            continue;
        }
        if let Some(inside) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
            let mut from = range.start + 1;
            for piece in inside.split(',') {
                let place = from + (piece.len() - piece.trim_start().len());
                from += piece.len() + 1;
                if piece.trim().is_empty() {
                    continue;
                }
                out.items.push(Item {
                    path: path.clone(),
                    line: number,
                    range: place..place + piece.trim().len(),
                    value: unquote(piece).to_owned(),
                    listed: true,
                });
            }
            continue;
        }
        out.items.push(Item {
            path,
            line: number,
            value: unquote(value).to_owned(),
            range,
            listed,
        });
    }
    out
}

/// Nom de variable : `[A-Za-z_][A-Za-z0-9_]*`.
fn is_variable(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Variables utilisées, une fois chacune (première ligne).
pub fn variables(text: &str) -> Vec<Variable> {
    let mut found: Vec<Variable> = Vec::new();
    let mut places: BTreeMap<&str, usize> = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        let mut rest = &line[..code_end(line)];
        while let Some(at) = rest.find('$') {
            rest = &rest[at + 1..];
            // `$$` = un vrai dollar.
            if let Some(after) = rest.strip_prefix('$') {
                rest = after;
                continue;
            }
            let (braces, body) = match rest.strip_prefix('{') {
                Some(body) => (true, body),
                None => (false, rest),
            };
            let end = body
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(body.len());
            let name = &body[..end];
            if !is_variable(name) {
                continue;
            }
            let default = braces
                && [":-", "-", ":+", "+"]
                    .iter()
                    .any(|mark| body[end..].starts_with(mark));
            match places.get(name).map(|place| &mut found[*place]) {
                // Un seul usage sans valeur par défaut suffit pour qu'elle soit nécessaire.
                Some(known) if known.default && !default => {
                    known.default = false;
                    known.line = index + 1;
                }
                Some(_) => {}
                None => {
                    places.insert(name, found.len());
                    found.push(Variable {
                        name: name.to_owned(),
                        line: index + 1,
                        default,
                    });
                }
            }
        }
    }
    found
}

/// Noms définis dans un `.env`, dans l'ordre.
pub fn env_names(text: &str) -> Vec<String> {
    env_lines(text)
        .into_iter()
        .filter_map(|(_, name)| name)
        .collect()
}

/// Lignes d'un `.env` qui portent une définition : (numéro, nom, ou rien si illisible). Une
/// valeur entre guillemets peut continuer sur les lignes suivantes.
fn env_lines(text: &str) -> Vec<(usize, Option<String>)> {
    let mut out = Vec::new();
    let mut inside: Option<char> = None;
    for (index, line) in text.lines().enumerate() {
        if let Some(quote) = inside {
            if line.contains(quote) {
                inside = None;
            }
            continue;
        }
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((name, value)) = line.split_once('=') else {
            out.push((index + 1, None));
            continue;
        };
        let name = name.trim();
        out.push((index + 1, is_variable(name).then(|| name.to_owned())));
        let value = value.trim();
        if let Some(quote) = value.chars().next().filter(|c| matches!(c, '"' | '\''))
            && !value[1..].contains(quote)
        {
            inside = Some(quote);
        }
    }
    out
}

/// Nombre de modifications d'une lettre entre deux noms courts.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = previous + usize::from(ca != *cb);
            previous = row[j + 1];
            row[j + 1] = cost.min(previous + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// Port publié sur toutes les adresses : port du conteneur, et texte à écrire à la place.
fn open_port(value: &str) -> Option<(u16, String)> {
    let (ports, kind) = match value.split_once('/') {
        Some((ports, kind)) => (ports, format!("/{kind}")),
        None => (value, String::new()),
    };
    let rest = ports.strip_prefix("0.0.0.0:").unwrap_or(ports);
    let (outside, inside) = rest.split_once(':')?;
    // Une adresse est déjà donnée, ou forme non comprise (variable, plage).
    if inside.contains(':') || !outside.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let port = inside.parse().ok()?;
    Some((port, format!("\"127.0.0.1:{outside}:{inside}{kind}\"")))
}

/// Vérifie un fichier compose. `whole` : c'est le seul fichier de la stack (sinon un réseau peut
/// être défini dans un autre). `env` : noms du `.env`, ou rien s'il n'a pas pu être lu.
pub fn compose(text: &str, whole: bool, env: Option<&[String]>, english: bool) -> Vec<Problem> {
    let tr = |fr: &str, en: &str| if english { en } else { fr }.to_owned();
    let read = read(text);
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (line, range) in read.tabs.iter().take(MAX_EACH) {
        let source = lines[line - 1];
        out.push(Problem {
            tone: Tone::Error,
            line: *line,
            title: tr("Tabulation dans l’indentation", "Tab in the indentation"),
            detail: tr(
                "YAML n’accepte que des espaces au début d’une ligne.",
                "YAML only accepts spaces at the start of a line.",
            ),
            fix: Some((
                Fix::Replace {
                    line: *line,
                    range: range.clone(),
                    with: source[range.clone()].replace('\t', "  "),
                },
                tr("Mettre des espaces", "Use spaces"),
            )),
        });
    }
    for (line, key) in read.twice.iter().take(MAX_EACH) {
        out.push(Problem {
            tone: Tone::Error,
            line: *line,
            title: tr("Clé en double", "Duplicate key"),
            detail: if english {
                format!("\u{201c}{key}\u{201d} is already given at this level.")
            } else {
                format!("« {key} » est déjà donnée à ce niveau.")
            },
            fix: None,
        });
    }

    // Noms définis dans les sections du haut du fichier.
    let mut defined: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut elsewhere = !whole;
    for item in &read.items {
        match item.path.as_slice() {
            [section, name, ..] if section == "networks" || section == "volumes" => {
                defined
                    .entry(section.as_str())
                    .or_default()
                    .insert(name.as_str());
            }
            // Des services ou des sections viennent d'un autre fichier.
            [top, ..] if top == "include" => elsewhere = true,
            [_, _, key, ..] if key == "extends" => elsewhere = true,
            _ => {}
        }
    }
    let undefined = |section: &'static str, item: &Item, name: &str| -> Option<Problem> {
        let empty = BTreeSet::new();
        let known = defined.get(section).unwrap_or(&empty);
        if elsewhere
            || name.contains('$')
            || known.contains(name)
            || (section == "networks" && name == "default")
        {
            return None;
        }
        let network = section == "networks";
        // Un nom très proche existe : faute de frappe probable.
        let near = known
            .iter()
            .filter(|k| name.len() > 2 && name.len().abs_diff(k.len()) <= 2)
            .take(MAX_EACH)
            .map(|k| (distance(name, k), *k))
            .filter(|(d, _)| *d <= 2)
            .min();
        let source = lines[item.line - 1];
        let place = source[item.range.clone()]
            .find(name)
            .map(|at| item.range.start + at..item.range.start + at + name.len());
        let fix = match (near, place) {
            (Some((_, near)), Some(range)) => (
                Fix::Replace {
                    line: item.line,
                    range,
                    with: near.to_owned(),
                },
                if english {
                    format!("Use \u{201c}{near}\u{201d}")
                } else {
                    format!("Mettre « {near} »")
                },
            ),
            _ => (
                Fix::Define {
                    section,
                    name: name.to_owned(),
                },
                if network {
                    tr("Définir ce réseau", "Define this network")
                } else {
                    tr("Définir ce volume", "Define this volume")
                },
            ),
        };
        Some(Problem {
            tone: Tone::Error,
            line: item.line,
            title: if network {
                tr("Réseau non défini", "Undefined network")
            } else {
                tr("Volume non défini", "Undefined volume")
            },
            detail: if english {
                format!("\u{201c}{name}\u{201d} is not in the \u{201c}{section}\u{201d} section.")
            } else {
                format!("« {name} » n’est pas dans la section « {section} ».")
            },
            fix: Some(fix),
        })
    };

    for item in &read.items {
        if out.len() >= 3 * MAX_EACH {
            break;
        }
        let [services, _, key, more @ ..] = item.path.as_slice() else {
            continue;
        };
        if services != "services" {
            continue;
        }
        match (key.as_str(), more) {
            ("networks", []) if item.listed => {
                out.extend(undefined("networks", item, &item.value));
            }
            ("networks", [name]) => {
                // Écrit comme une clé : l'erreur porte sur la ligne, sans morceau à remplacer.
                out.extend(undefined("networks", item, name));
            }
            ("volumes", []) if item.listed => {
                // `nom:/chemin` ; un chemin commence par `/`, `.`, `~` ou une variable.
                if let Some((name, _)) = item.value.split_once(':')
                    && name.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && name.len() > 1
                {
                    out.extend(undefined("volumes", item, name));
                }
            }
            ("ports", []) if item.listed => {
                if let Some((port, with)) = open_port(&item.value)
                    && PRIVATE_PORTS.contains(&port)
                {
                    out.push(Problem {
                        tone: Tone::Warning,
                        line: item.line,
                        title: tr(
                            "Service sensible ouvert à tous",
                            "Sensitive service open to everyone",
                        ),
                        detail: if english {
                            format!("Port {port} listens on every address of the server.")
                        } else {
                            format!("Le port {port} écoute sur toutes les adresses du serveur.")
                        },
                        fix: Some((
                            Fix::Replace {
                                line: item.line,
                                range: item.range.clone(),
                                with,
                            },
                            tr("Limiter à 127.0.0.1", "Only on 127.0.0.1"),
                        )),
                    });
                }
            }
            ("image", []) if !item.listed => {
                let image = item.value.as_str();
                let name = image.rsplit('/').next().unwrap_or(image);
                if image.is_empty() || image.contains(['$', '@']) {
                    continue;
                }
                if name.ends_with(":latest") || !name.contains(':') {
                    out.push(Problem {
                        tone: Tone::Warning,
                        line: item.line,
                        title: tr("Image sans version fixe", "Image without a fixed version"),
                        detail: if english {
                            format!("{image} may change at each download.")
                        } else {
                            format!("{image} peut changer à chaque téléchargement.")
                        },
                        fix: None,
                    });
                }
            }
            _ => {}
        }
    }
    if let Some(env) = env {
        let env: BTreeSet<&str> = env.iter().map(String::as_str).collect();
        let missing = variables(text)
            .into_iter()
            .filter(|v| !v.default && !env.contains(v.name.as_str()));
        for variable in missing.take(MAX_EACH) {
            out.push(Problem {
                tone: Tone::Warning,
                line: variable.line,
                title: tr("Variable manquante", "Missing variable"),
                detail: if english {
                    format!("{} is not in the .env file.", variable.name)
                } else {
                    format!("{} n’est pas dans le fichier .env.", variable.name)
                },
                fix: Some((
                    Fix::Variable(variable.name),
                    tr("Ajouter au .env", "Add to .env"),
                )),
            });
        }
    }
    sort(&mut out);
    out
}

/// Vérifie un `.env` (aucune valeur n'est reprise dans les messages).
pub fn env(text: &str, english: bool) -> Vec<Problem> {
    let mut out = Vec::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for (line, name) in env_lines(text) {
        let (tone, fr, en, detail_fr, detail_en) = match name {
            None => (
                Tone::Error,
                "Ligne illisible",
                "Unreadable line",
                "Forme attendue : NOM=valeur.".to_owned(),
                "Expected form: NAME=value.".to_owned(),
            ),
            Some(name) => match seen.insert(name.clone(), line) {
                Some(first) => (
                    Tone::Warning,
                    "Variable en double",
                    "Duplicate variable",
                    format!("{name} est déjà donnée ligne {first} ; la dernière l’emporte."),
                    format!("{name} is already given on line {first}; the last one wins."),
                ),
                None => continue,
            },
        };
        out.push(Problem {
            tone,
            line,
            title: if english { en } else { fr }.to_owned(),
            detail: if english { detail_en } else { detail_fr },
            fix: None,
        });
    }
    sort(&mut out);
    out
}

/// Erreurs d'abord, puis dans l'ordre du fichier.
pub fn sort(problems: &mut [Problem]) {
    problems.sort_by_key(|p| (p.tone != Tone::Error, p.line));
}

/// Applique une correction ; donne le nouveau texte et la ligne à montrer.
pub fn apply(text: &str, fix: &Fix) -> Option<(String, usize)> {
    match fix {
        Fix::Replace { line, range, with } => {
            let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
            let target = lines.get_mut(line - 1)?;
            // Le texte a pu changer depuis la vérification.
            target.get(range.clone())?;
            target.replace_range(range.clone(), with);
            Some((lines.join("\n"), *line))
        }
        Fix::Define { section, name } => {
            let mut lines: Vec<&str> = text.split('\n').collect();
            let header = format!("{section}:");
            let found = lines
                .iter()
                .position(|l| l[..code_end(l)].trim_end() == header);
            let entry = format!("  {name}:");
            let at = match found {
                Some(at) => {
                    // Même indentation que les autres noms de la section.
                    let indent = lines[at + 1..]
                        .iter()
                        .find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
                        .map(|l| l.len() - l.trim_start().len())
                        .filter(|n| *n > 0)
                        .unwrap_or(2);
                    let entry = format!("{}{name}:", " ".repeat(indent));
                    lines.insert(at + 1, &entry);
                    return Some((lines.join("\n"), at + 2));
                }
                // La section existe sous une autre forme (`networks: {…}`) : pas touchée.
                None if lines.iter().any(|l| l.starts_with(&header)) => return None,
                None => {
                    while lines.last().is_some_and(|l| l.trim().is_empty()) {
                        lines.pop();
                    }
                    lines.extend(["", &header, &entry]);
                    lines.len()
                }
            };
            Some((format!("{}\n", lines.join("\n")), at))
        }
        Fix::Variable(name) => {
            let mut text = text.to_owned();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!("{name}=\n"));
            let line = text.lines().count();
            Some((text, line))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SITE: &str = "\
# La stack du site
services:
  web:
    image: nginx:latest
    ports:
      - \"8080:80\"
    networks: [frnt]
    depends_on:
      - db
  db:
    image: postgres:16
    environment:
      POSTGRES_PASSWORD: ${DB_PASSWORD}
      TZ: ${TZ:-Europe/Paris}
    ports: [5432:5432, '127.0.0.1:6379:6379']
    volumes:
      - pgdata:/var/lib/postgresql/data
      - ./init:/docker-entrypoint-initdb.d
      - /etc/localtime:/etc/localtime:ro
    networks:
      - back
  mail:
    image: ghcr.io/x/mail@sha256:0123
    command: |
      networks: [nope]
      ports: \"3306:3306\"
    networks:
      front:
        aliases: [smtp]
networks:
  front:
  back:
    internal: true
";

    fn titles(problems: &[Problem]) -> Vec<(usize, &str)> {
        problems
            .iter()
            .map(|p| (p.line, p.title.as_str()))
            .collect()
    }

    fn check(text: &str) -> Vec<Problem> {
        compose(text, true, Some(&["DB_PASSWORD".to_owned()]), false)
    }

    #[test]
    fn the_usual_mistakes_are_found_and_nothing_else() {
        let problems = check(SITE);
        assert_eq!(
            titles(&problems),
            [
                (7, "Réseau non défini"),
                (17, "Volume non défini"),
                (4, "Image sans version fixe"),
                (15, "Service sensible ouvert à tous"),
            ]
        );
        // Sans `.env` lu, rien n'est dit des variables ; vide, il en manque une.
        assert_eq!(compose(SITE, true, None, false).len(), 4);
        let missing = compose(SITE, true, Some(&[]), true);
        assert_eq!(missing.len(), 5);
        assert_eq!(missing[3].detail, "DB_PASSWORD is not in the .env file.");
        // Plusieurs fichiers : le réseau est peut-être dans un autre.
        assert_eq!(compose(SITE, false, None, false).len(), 2);
    }

    #[test]
    fn every_fix_removes_its_problem_and_only_that() {
        let mut text = SITE.to_owned();
        for expected in [3, 2, 1] {
            let problems = check(&text);
            let (fix, _) = problems.iter().find_map(|p| p.fix.clone()).unwrap();
            let (fixed, line) = apply(&text, &fix).unwrap();
            assert!(line >= 1);
            text = fixed;
            assert_eq!(check(&text).len(), expected, "{text}");
        }
        assert!(text.contains("    networks: [front]\n"));
        assert!(text.contains("ports: [\"127.0.0.1:5432:5432\", '127.0.0.1:6379:6379']"));
        assert!(text.ends_with("    internal: true\n\nvolumes:\n  pgdata:\n"));
        assert_eq!(text.lines().count(), SITE.lines().count() + 3);
    }

    #[test]
    fn a_name_is_added_to_an_existing_section_with_its_indentation() {
        let text = "services:\n    a:\n        networks: [x, yy]\nnetworks: # ici\n    x:\n";
        let (fix, label) = check(text)[0].fix.clone().unwrap();
        assert_eq!(label, "Définir ce réseau");
        let (fixed, line) = apply(text, &fix).unwrap();
        assert!(
            fixed.ends_with("networks: # ici\n    yy:\n    x:\n"),
            "{fixed}"
        );
        assert_eq!(line, 5);
        // Forme non comprise : pas touchée.
        let odd = "networks: { x: }\n";
        let fix = Fix::Define {
            section: "networks",
            name: "y".into(),
        };
        assert_eq!(apply(odd, &fix), None);
    }

    #[test]
    fn tabs_and_duplicate_keys_are_errors() {
        let text = "services:\n  a:\n\timage: x:1\n  a:\n    image: y:1\n    image: z:1\n";
        let problems = check(text);
        assert_eq!(
            titles(&problems),
            [
                (3, "Tabulation dans l’indentation"),
                (4, "Clé en double"),
                (6, "Clé en double")
            ]
        );
        // La même clé dans deux services ou deux éléments de liste n'est pas un double.
        let fine = "services:\n  a:\n    ports:\n      - target: 80\n        published: 1\n      - target: 81\n        published: 2\n  b:\n    ports:\n      - 80\n";
        assert_eq!(check(fine), []);
    }

    #[test]
    fn ports_are_understood_or_left_alone() {
        assert_eq!(
            open_port("0.0.0.0:3306:3306/tcp"),
            Some((3306, "\"127.0.0.1:3306:3306/tcp\"".into()))
        );
        for left in [
            "5432",
            "127.0.0.1:1:5432",
            "${P}:5432",
            "1-2:3-4",
            "[::1]:1:2",
            "",
        ] {
            assert_eq!(open_port(left), None, "{left}");
        }
    }

    #[test]
    fn variables_and_env_files_are_read_without_their_values() {
        let found = variables("a: $A ${B:-x} $$C ${D:?needed}\nb: ${B} ${1x} $ # ${E}\n");
        let short: Vec<_> = found
            .iter()
            .map(|v| (v.name.as_str(), v.line, v.default))
            .collect();
        assert_eq!(short, [("A", 1, false), ("B", 2, false), ("D", 1, false)]);

        let text =
            "# commentaire\nA=1\nexport B='deux\nlignes=non'\npas de signe\nA=s3cret\n1X=2\n";
        assert_eq!(env_names(text), ["A", "B", "A"]);
        let problems = env(text, false);
        assert_eq!(
            titles(&problems),
            [
                (5, "Ligne illisible"),
                (7, "Ligne illisible"),
                (6, "Variable en double")
            ]
        );
        assert!(!format!("{problems:?}").contains("s3cret"));
    }

    #[test]
    fn odd_files_never_crash() {
        for text in [
            "",
            "-",
            "- - -\n-",
            "é: 'à\n  ü: [ç, \"\n#",
            ":\n::\n - :",
            "a: [",
            "a: ]\n\t",
            "services:\n  é:\n    networks: [é]\n    ports: ['é:é']\n    image:\n",
            "---\n%x\n...",
        ] {
            for problem in check(text) {
                if let Some((fix, _)) = problem.fix {
                    apply(text, &fix);
                }
            }
            env(text, true);
            variables(text);
        }
        // Le plus grand fichier permis, le pire cas : une clé par ligne.
        let big: String = (0..6000).map(|i| format!("k{i}: $V\n")).collect();
        assert_eq!(check(&big).len(), 1);
    }
}
