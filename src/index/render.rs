use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::io;

use crate::config::KbRoot;
use crate::notes::NoteEntry;
use crate::store::{EntryKind, Inventory};

const TOP_TAGS: usize = 8;

pub(crate) fn ref_names(root: &KbRoot, policy: &mut Inventory<'_>) -> io::Result<Vec<String>> {
    let dir = root.path().join("refs");
    if !policy.directory(&dir)? {
        return Ok(Vec::new());
    }
    policy.names(&dir, EntryKind::Visible)
}

/// Render the topic map and count the notes in it. Its size follows the number
/// of domains, so agents can read it whole however many notes there are.
pub(super) fn render(notes: &[NoteEntry], refs: &[String]) -> (String, usize) {
    let mut domains = BTreeMap::<String, (usize, BTreeMap<&str, usize>)>::new();
    let mut count = 0;
    for entry in notes {
        let Ok(note) = &entry.parsed else { continue };
        if note.scalar("type") == Some("session") || note.scalar("status") == Some("superseded") {
            continue;
        }
        let mut domain = note.text("domain", "misc").to_lowercase();
        if domain.is_empty() {
            domain.push_str("misc");
        }
        let (size, tags) = domains.entry(domain).or_default();
        *size += 1;
        for tag in note.items("tags") {
            *tags.entry(tag).or_default() += 1;
        }
        count += 1;
    }
    let documents = refs.iter().filter(|name| name.ends_with(".md")).count();
    let mut lines = vec![
        "# Knowbox topics".to_owned(),
        String::new(),
        format!(
            "**{count} notes** and {documents} long documents. Generated, do not edit. Conventions: SCHEMA.md."
        ),
        "Find notes: `knowbox search WORDS`. Open one: `knowbox show ID`. All titles of a domain: `knowbox list --domain NAME`.".to_owned(),
        "Past sessions: `knowbox recent --here`. Long documents: `knowbox refs WORD`.".to_owned(),
        String::new(),
        "Domains with their number of notes and most used tags:".to_owned(),
        String::new(),
    ];
    // Both sorts are stable, so equal counts stay in name order.
    let mut domains: Vec<_> = domains.into_iter().collect();
    domains.sort_by_key(|(_, (size, _))| Reverse(*size));
    for (domain, (size, tags)) in domains {
        let mut tags: Vec<_> = tags
            .into_iter()
            .filter(|(tag, _)| !tag.is_empty() && *tag != domain)
            .collect();
        tags.sort_by_key(|(_, uses)| Reverse(*uses));
        let tags: Vec<_> = tags.iter().take(TOP_TAGS).map(|(tag, _)| *tag).collect();
        let separator = if tags.is_empty() { "" } else { ": " };
        lines.push(format!("- {domain} ({size}){separator}{}", tags.join(", ")));
    }
    lines.push(String::new());
    (lines.join("\n"), count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notes;

    fn entry(frontmatter: &str) -> NoteEntry {
        NoteEntry {
            relative: String::new(),
            size: 0,
            sha1: String::new(),
            lf_sha1: None,
            parsed: notes::parse(format!("---\n{frontmatter}\n---\n").as_bytes()),
        }
    }

    #[test]
    fn map_counts_live_notes_per_domain_with_their_most_used_tags() {
        let notes = [
            entry("domain: git\ntags: [rebase, git]"),
            entry("domain: Docker\ntags: [compose, volumes]"),
            entry("domain: docker\ntags: [volumes, a, b, c, d, e, f, g]"),
            entry("domain: ansible"),
            entry("domain: docker\nstatus: superseded\ntags: [retired]"),
            entry("domain: sessions\ntype: session\ntags: [session]"),
        ];
        let refs = ["guide.md".to_owned(), "data.json".to_owned()];
        let (map, count) = render(&notes, &refs);
        assert_eq!(count, 4);
        let (head, domains) = map.split_once("most used tags:\n\n").unwrap_or_default();
        assert!(
            head.contains("\n**4 notes** and 1 long documents. "),
            "{head}"
        );
        assert_eq!(
            domains,
            "- docker (2): volumes, a, b, c, compose, d, e, f\n- ansible (1)\n- git (1): rebase\n"
        );
    }
}
