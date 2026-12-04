const SUMMARY: &str = "[kanade-run-summary]\n";
const ORIGINAL: &str = "[kanade-original #";

pub(super) struct ManagedTopic<'a> {
    notes: &'a str,
    directive: &'a str,
    label: &'a str,
    original: Option<&'a str>,
}

fn reserved(line: &str) -> bool {
    line.starts_with("[kanade-run") || line.starts_with("[kanade-original")
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.encode_utf16().count() <= 100 && !name.contains(char::is_control)
}

impl<'a> ManagedTopic<'a> {
    pub(super) fn parse(topic: &'a str) -> Option<Self> {
        let topic = topic.strip_suffix('\n').unwrap_or(topic);
        let directive = topic.rsplit('\n').next()?;
        let label = if directive == "[kanade-runs]" {
            ""
        } else {
            let label = directive.strip_prefix("[kanade-runs ")?.strip_suffix(']')?;
            if label.is_empty()
                || label.len() > 12
                || !label.split('-').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                })
            {
                return None;
            }
            label
        };

        let body = topic.strip_suffix(directive)?;
        let notes_len = body
            .split_inclusive('\n')
            .take_while(|line| !reserved(line))
            .map(str::len)
            .sum();
        let (notes, block) = body.split_at(notes_len);
        let original = if block.is_empty() {
            None
        } else {
            let (summary, footer) = block
                .strip_prefix(SUMMARY)?
                .strip_suffix('\n')?
                .rsplit_once('\n')?;
            let original = footer.strip_prefix(ORIGINAL)?.strip_suffix(']')?;
            if summary.is_empty() || summary.lines().any(reserved) || !valid_name(original) {
                return None;
            }
            Some(original)
        };
        Some(Self {
            notes,
            directive,
            label,
            original,
        })
    }

    pub(super) fn label(&self) -> &str {
        self.label
    }

    pub(super) fn desired(
        &self,
        current_name: &str,
        rendered: Option<(String, String)>,
    ) -> Option<(String, String)> {
        let original = self.original.unwrap_or(current_name);
        let (name, topic) = match rendered {
            Some((name, summary)) => {
                if !valid_name(original) || summary.is_empty() || summary.lines().any(reserved) {
                    return None;
                }
                let topic = format!(
                    "{}{SUMMARY}{summary}\n{ORIGINAL}{original}]\n{}",
                    self.notes, self.directive
                );
                (name, topic)
            }
            None => (
                original.to_owned(),
                format!("{}{}", self.notes, self.directive),
            ),
        };
        (topic.encode_utf16().count() <= 1024).then_some((name, topic))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_and_restore_preserve_notes_label_and_original_name() {
        let initial = "Pinned info 🎵\n\n[kanade-runs jomi]";
        let managed = ManagedTopic::parse(initial).unwrap();
        assert_eq!(managed.label(), "jomi");
        let rendered = || Some(("jomi-kalos".into(), "Extreme Kalos · 3-man".into()));
        let (name, topic) = managed.desired("original-⭐", rendered()).unwrap();
        let managed = ManagedTopic::parse(&topic).unwrap();
        assert_eq!(managed.desired(&name, rendered()).unwrap().1, topic);
        let edited = topic
            .replace("Pinned info", "New info")
            .replace("[kanade-runs jomi]", "[kanade-runs]");
        let managed = ManagedTopic::parse(&edited).unwrap();
        assert_eq!(managed.label(), "");
        let (name, topic) = managed.desired(&name, None).unwrap();
        assert_eq!(name, "original-⭐");
        assert_eq!(topic, "New info 🎵\n\n[kanade-runs]");
    }

    #[test]
    fn refuses_missing_opt_in_broken_blocks_and_invalid_labels() {
        for invalid in [
            "",
            "ordinary notes",
            "[kanade-runs]\nmore notes",
            "[kanade-runs]\n[kanade-runs]",
            "[kanade-original #old]\n[kanade-runs]",
            "[kanade-run-summary]\nsummary\n[kanade-runs]",
            "[kanade-run-summary]\nsummary\n[kanade-original #]\n[kanade-runs]",
            "[kanade-runs ]",
            "[kanade-runs a--b]",
            "[kanade-runs Jomi]",
            "[kanade-runs 1234567890123]",
        ] {
            assert!(ManagedTopic::parse(invalid).is_none(), "{invalid}");
        }
        assert_eq!(
            ManagedTopic::parse("[kanade-runs team-2]\n")
                .unwrap()
                .label(),
            "team-2"
        );
    }

    #[test]
    fn oversized_topic_skips_the_entire_edit() {
        let topic = format!("{}\n[kanade-runs]", "🎵".repeat(490));
        let managed = ManagedTopic::parse(&topic).unwrap();
        assert!(
            managed
                .desired("old", Some(("new".into(), "Long enough summary".into())))
                .is_none()
        );
        assert_eq!(managed.desired("old", None).unwrap(), ("old".into(), topic));
    }
}
