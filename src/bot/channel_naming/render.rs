use std::collections::BTreeMap;

use kanade_domain::{catalog::BossTable, schedule::FixedRun};

const NAME_LIMIT: usize = 28;
const SUMMARY_LIMIT: usize = 800;

struct Family<'a> {
    first: usize,
    code: String,
    title: &'a str,
    // Catalog difficulty order, prefix and display name, then party size and timing count.
    groups: BTreeMap<(usize, &'a str, &'a str), BTreeMap<usize, usize>>,
}

pub(super) fn render(
    runs: &[&FixedRun],
    label: &str,
    catalog: &BossTable,
) -> Option<(String, String)> {
    let mut runs = runs.to_vec();
    runs.sort_unstable_by_key(|run| (run.weekday.num_days_from_monday(), run.time, &run.id));
    let mut families = BTreeMap::new();
    for run in runs {
        for token in &run.bosses {
            let (short, title, difficulty) = match catalog.split(token) {
                Some((difficulty, boss)) => (
                    boss.short(),
                    boss.full(),
                    (
                        catalog
                            .difficulties()
                            .iter()
                            .position(|d| d == difficulty)
                            .unwrap(),
                        difficulty.letter(),
                        difficulty.label(),
                    ),
                ),
                None => (token.as_str(), token.as_str(), (usize::MAX, "", "")),
            };
            let first = families.len();
            let family = families.entry(short).or_insert_with(|| Family {
                first,
                code: family_code(short),
                title,
                groups: BTreeMap::new(),
            });
            *family
                .groups
                .entry(difficulty)
                .or_default()
                .entry(run.participants.len())
                .or_default() += 1;
        }
    }
    if families.is_empty() {
        return None;
    }
    let mut families: Vec<_> = families.into_values().collect();
    families.sort_unstable_by_key(|f| f.first);
    let mut codes: Vec<_> = families.iter().map(|family| family.code.clone()).collect();
    if let [family] = families.as_slice()
        && family.groups.len() == 1
        && let Some((_, prefix, _)) = family.groups.keys().next()
    {
        codes[0].insert_str(0, prefix);
    }
    Some((name(&codes, label), summary(&families)))
}

fn family_code(short: &str) -> String {
    let short = match short {
        "MaleficStar" => "star",
        "Carling" => "karling",
        other => other,
    };
    let slug: String = short
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if slug.is_empty() { "boss".into() } else { slug }
}

fn name(codes: &[String], label: &str) -> String {
    let prefix = if label.is_empty() {
        String::new()
    } else {
        format!("{label}-")
    };
    let max = if codes.len() <= 3 { codes.len() } else { 2 };
    for shown in (1..=max).rev() {
        let mut candidate = format!("{prefix}{}", codes[..shown].join("-"));
        if shown < codes.len() {
            candidate.push_str(&format!("-{}more", codes.len() - shown));
        }
        if candidate.len() <= NAME_LIMIT {
            return candidate;
        }
    }
    format!(
        "{prefix}{}-boss{}",
        codes.len(),
        if codes.len() == 1 { "" } else { "es" }
    )
}

fn summary(families: &[Family<'_>]) -> String {
    let mut lines = Vec::new();
    let mut units = 0;
    for (i, family) in families.iter().enumerate() {
        let mut details = Vec::new();
        for ((_, _, difficulty), sizes) in &family.groups {
            let sizes: Vec<_> = sizes
                .iter()
                .map(|(size, count)| {
                    if *count == 1 {
                        format!("{size}-man")
                    } else {
                        format!("{size}-man ×{count}")
                    }
                })
                .collect();
            details.push(
                format!("{difficulty} {}", sizes.join(" / "))
                    .trim_start()
                    .to_owned(),
            );
        }
        let line = format!(
            "{} · {}",
            family
                .title
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            details.join(" / ")
        );
        let cost = usize::from(i > 0) + line.encode_utf16().count();
        let remaining = families.len() - i - 1;
        let reserve = if remaining == 0 {
            0
        } else {
            format!("\n+{remaining} more").len()
        };
        if units + cost + reserve > SUMMARY_LIMIT {
            lines.push(format!("+{} more", remaining + 1));
            break;
        }
        units += cost;
        lines.push(line);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn run(id: usize, bosses: &[&str], size: usize) -> FixedRun {
        FixedRun {
            id: id.to_string(),
            weekday: chrono::Weekday::Mon,
            time: chrono::NaiveTime::from_hms_opt(0, id as u32, 0).unwrap(),
            bosses: bosses.iter().map(|s| s.to_string()).collect(),
            participants: (0..size).map(|n| n.to_string()).collect(),
            channel_id: None,
            owner_id: String::new(),
            note: None,
            owner_pinned: false,
            attendance_default: Default::default(),
            standing: Vec::new(),
        }
    }

    fn catalog() -> BossTable {
        kanade_files::load_catalog(&Path::new(env!("CARGO_MANIFEST_DIR")).join("boss/bosses.yaml"))
            .unwrap()
    }

    #[test]
    fn six_timings_share_three_families_and_keep_each_difficulty_and_party_size() {
        let rows = [
            run(0, &["XKalos"], 3),
            run(1, &["XKalos"], 5),
            run(2, &["HMaleficStar"], 3),
            run(3, &["NCarling"], 3),
            run(4, &["NMaleficStar"], 3),
            run(5, &["HCarling"], 6),
        ];
        let reversed: Vec<_> = rows.iter().rev().collect();
        let (name, topic) = render(&reversed, "", &catalog()).unwrap();
        assert_eq!(name, "kalos-star-karling");
        assert_eq!(
            topic,
            "Gatekeeper Kalos · Extreme 3-man / 5-man\nRadiant Malefic Star · Normal 3-man / Hard 3-man\nKarling · Normal 3-man / Hard 6-man"
        );
    }

    #[test]
    fn name_keeps_a_shared_difficulty_and_whole_family_codes() {
        let catalog = catalog();
        let first = run(0, &["HLimbo"], 3);
        let second = run(1, &["HLimbo"], 3);
        assert_eq!(
            render(&[&first, &second], "jomi", &catalog).unwrap(),
            ("jomi-hlimbo".into(), "Limbo · Hard 3-man ×2".into())
        );
        let mixed = run(2, &["NLimbo", "XKalos", "HCarling", "HMaleficStar"], 3);
        assert_eq!(
            render(&[&mixed], "", &catalog).unwrap().0,
            "limbo-kalos-2more"
        );
        assert_eq!(
            render(&[&mixed], "abcdefghijkl", &catalog).unwrap().0,
            "abcdefghijkl-limbo-3more"
        );
        assert_eq!(render(&[], "", &catalog), None);
    }

    #[test]
    fn overflow_keeps_complete_topic_lines_and_counts_hidden_families() {
        let unusual = "🌟".repeat(390);
        let row = run(0, &["XKalos", &unusual, "HLimbo"], 5);
        let (_, topic) = render(&[&row], "", &catalog()).unwrap();
        assert!(topic.encode_utf16().count() <= SUMMARY_LIMIT);
        assert_eq!(topic, "Gatekeeper Kalos · Extreme 5-man\n+2 more");
    }
}
