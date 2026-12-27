//! Déploiements d'une stack : ceux lancés depuis SSHRUST (retenus par hôte, sans leur sortie)
//! et l'âge des conteneurs en place. Docker ne garde aucun historique : pour un déploiement
//! fait par un autre outil, seule la date de création des conteneurs reste.
//!
//! Un plugin n'a pas d'horloge : l'heure est celle du serveur (`/info`), dans son fuseau.

use serde_json::{Value, json};
use sshrust_plugin_sdk::api::ComposeAction;

/// Lancements retenus par hôte.
const MAX_PAST: usize = 300;
/// Conteneurs créés à moins de ce délai (secondes) : un seul déploiement.
const SAME: i64 = 300;

/// Heure du serveur : secondes depuis 1970 et décalage du fuseau.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clock {
    pub now: i64,
    pub offset: i64,
}

/// Commande lancée depuis SSHRUST, terminée.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Past {
    pub project: String,
    pub action: ComposeAction,
    pub ok: bool,
    pub time: i64,
    /// Fait par un autre outil : vu à la date de création des conteneurs.
    pub seen: bool,
}

/// Jours depuis 1970 d'une date (calendrier grégorien).
fn days(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year - era * 400;
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

/// Date d'un nombre de jours depuis 1970 : année, mois, jour.
fn civil(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days.rem_euclid(146_097);
    let years = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * years + years / 4 - years / 100);
    let month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = years + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// Jour d'une date en secondes depuis 1970 (UTC), vide si inconnue.
pub fn day(time: i64, english: bool) -> String {
    if time <= 0 {
        return String::new();
    }
    let (year, month, day) = civil(time.div_euclid(86_400));
    if english {
        format!("{year}-{month:02}-{day:02}")
    } else {
        format!("{day:02}/{month:02}/{year}")
    }
}

impl Clock {
    /// `SystemTime` de `/info` : `2026-12-26T05:00:12.5+01:00` ou `…Z`.
    pub fn parse(text: &str) -> Option<Self> {
        let number = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
        let day = days(number(0, 4)?, number(5, 7)?, number(8, 10)?);
        let time = number(11, 13)? * 3600 + number(14, 16)? * 60 + number(17, 19)?;
        let zone = text.get(19..)?.trim_start_matches(['.', ',']);
        let zone = zone.trim_start_matches(|c: char| c.is_ascii_digit());
        let offset = match zone.as_bytes().first()? {
            b'Z' => 0,
            sign @ (b'+' | b'-') => {
                let hours: i64 = zone.get(1..3)?.parse().ok()?;
                let minutes: i64 = zone.get(4..6)?.parse().ok()?;
                let offset = hours * 3600 + minutes * 60;
                if *sign == b'-' { -offset } else { offset }
            }
            _ => return None,
        };
        Some(Self {
            now: day * 86_400 + time - offset,
            offset,
        })
    }

    /// « 24/12/2026 14:02 · il y a 2 j ».
    pub fn describe(&self, time: i64, english: bool) -> String {
        let local = time + self.offset;
        let (year, month, day) = civil(local.div_euclid(86_400));
        let minutes = local.rem_euclid(86_400) / 60;
        let (hour, minute) = (minutes / 60, minutes % 60);
        let ago = age(self.now - time, english);
        if english {
            format!("{year}-{month:02}-{day:02} {hour:02}:{minute:02} · {ago}")
        } else {
            format!("{day:02}/{month:02}/{year} {hour:02}:{minute:02} · {ago}")
        }
    }
}

impl Clock {
    /// « 14:32:08 » le jour même, « 25/12 14:32 » avant.
    pub fn moment(&self, time: i64, english: bool) -> String {
        let local = time + self.offset;
        let day = local.div_euclid(86_400);
        let seconds = local.rem_euclid(86_400);
        let (hour, minute) = (seconds / 3600, seconds / 60 % 60);
        // L'heure du serveur a été lue avant : un événement plus récent est « aujourd'hui ».
        if day >= (self.now + self.offset).div_euclid(86_400) {
            return format!("{hour:02}:{minute:02}:{:02}", seconds % 60);
        }
        let (_, month, day) = civil(day);
        if english {
            format!("{month:02}-{day:02} {hour:02}:{minute:02}")
        } else {
            format!("{day:02}/{month:02} {hour:02}:{minute:02}")
        }
    }
}

fn age(seconds: i64, english: bool) -> String {
    let (count, fr, en) = match seconds.max(0) {
        s if s < 60 => {
            return if english {
                "just now"
            } else {
                "à l’instant"
            }
            .into();
        }
        s if s < 3600 => (s / 60, "min", "min"),
        s if s < 86_400 => (s / 3600, "h", "h"),
        s => (s / 86_400, "j", "d"),
    };
    if english {
        format!("{count} {en} ago")
    } else {
        format!("il y a {count} {fr}")
    }
}

fn word(action: ComposeAction) -> Option<&'static str> {
    Some(match action {
        ComposeAction::Up => "up",
        ComposeAction::Down => "down",
        ComposeAction::Restart => "restart",
        ComposeAction::Pull => "pull",
        _ => return None,
    })
}

/// Texte retenu par SSHRUST : ni sortie de commande, ni contenu de fichier.
pub fn save(past: &[Past]) -> String {
    let list: Vec<Value> = past
        .iter()
        .filter_map(|p| {
            Some(json!({ "p": p.project, "a": word(p.action)?, "ok": p.ok, "t": p.time, "s": p.seen }))
        })
        .collect();
    Value::Array(list).to_string()
}

pub fn load(text: &str) -> Vec<Past> {
    let json: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    json.as_array()
        .into_iter()
        .flatten()
        .take(MAX_PAST)
        .filter_map(|p| {
            let action = match p["a"].as_str()? {
                "up" => ComposeAction::Up,
                "down" => ComposeAction::Down,
                "restart" => ComposeAction::Restart,
                "pull" => ComposeAction::Pull,
                _ => return None,
            };
            Some(Past {
                project: p["p"].as_str()?.to_owned(),
                action,
                ok: p["ok"].as_bool()?,
                time: p["t"].as_i64()?,
                seen: p["s"].as_bool() == Some(true),
            })
        })
        .collect()
}

/// Ajoute au début (le plus récent d'abord).
pub fn add(past: &mut Vec<Past>, new: Past) {
    past.insert(0, new);
    past.truncate(MAX_PAST);
}

/// Conteneurs de `project` créés à `time` : retient le déploiement s'il n'est pas déjà connu.
/// `true` si la liste a changé.
pub fn see(past: &mut Vec<Past>, project: &str, time: i64) -> bool {
    let last = past
        .iter_mut()
        .filter(|p| p.project == project && p.action == ComposeAction::Up)
        .max_by_key(|p| p.time);
    match last {
        Some(last) if time <= last.time => return false,
        Some(last) if last.seen && time - last.time < SAME => last.time = time,
        _ => past.push(Past {
            project: project.to_owned(),
            action: ComposeAction::Up,
            ok: true,
            time,
            seen: true,
        }),
    }
    past.sort_by_key(|p| std::cmp::Reverse(p.time));
    past.truncate(MAX_PAST);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_times_are_read_and_shown_in_its_zone() {
        let clock = Clock::parse("2026-12-26T05:10:00.123456789+01:00").unwrap();
        assert_eq!(clock.offset, 3600);
        let utc = Clock::parse("2026-12-26T04:10:00Z").unwrap();
        assert_eq!((utc.now, utc.offset), (clock.now, 0));
        assert_eq!(utc.now, 1_798_258_200);
        assert_eq!(
            clock.describe(clock.now - 2 * 86_400, false),
            "24/12/2026 05:10 · il y a 2 j"
        );
        assert_eq!(
            clock.describe(clock.now - 90, true),
            "2026-12-26 05:08 · 1 min ago"
        );
        for (time, date) in [(0, "01/01/1970 00:00"), (951_782_400, "29/02/2000 00:00")] {
            assert!(utc.describe(time, false).starts_with(date), "{date}");
        }
        for bad in [
            "",
            "hier",
            "2026-12-26",
            "2026-12-26T05:10:00",
            "é026-12-26T",
        ] {
            assert_eq!(Clock::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn past_runs_are_kept_newest_first_and_bounded() {
        let mut past = Vec::new();
        for time in 0..310 {
            let project = "web".to_owned();
            let action = ComposeAction::Up;
            add(
                &mut past,
                Past {
                    project,
                    action,
                    ok: time % 2 == 0,
                    time,
                    seen: false,
                },
            );
        }
        assert_eq!((past.len(), past[0].time), (300, 309));
        assert_eq!(load(&save(&past)), past);
        assert!(load("pas du json").is_empty());
        assert!(load(r#"[{"p":"x","a":"rm","ok":true,"t":1}]"#).is_empty());
    }
}
