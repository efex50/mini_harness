use super::parse::fence;
use super::{CheckedSection, DesignLoopState, Phase, QuorumMode, Verdict};

// ---------------------------------------------------------------------------------------------
// Consensus
// ---------------------------------------------------------------------------------------------

/// Approvals needed on the current SHA.
pub fn quorum(mode: QuorumMode, active_voters: usize) -> usize {
    match mode {
        QuorumMode::TwoThirds => (2 * active_voters).div_ceil(3).max(2),
        QuorumMode::Unanimous => active_voters,
    }
}

/// The consensus predicate (plan §3.2). `Abstain` never counts toward quorum.
pub fn converged(state: &DesignLoopState) -> bool {
    if !matches!(state.phase, Phase::Reviewing { .. })
        || state.ledger.open_blocking() != 0
        || state.ledger.needs_human() != 0
        || state.current_rev < 2
    {
        return false;
    }
    let active: Vec<_> = state.panelists.iter().filter(|p| !p.dropped).collect();
    let mut approvals = 0;
    for panelist in &active {
        let Some(vote) = &panelist.last_vote else {
            return false;
        };
        if vote.rev_sha != state.current_sha
            || !matches!(vote.verdict, Verdict::Approve | Verdict::Abstain)
            || !vote.substantive_pass
        {
            return false;
        }
        if vote.verdict == Verdict::Approve {
            approvals += 1;
        }
    }
    !active.is_empty() && approvals >= quorum(state.cfg.quorum_mode, active.len())
}

/// Titles of `# ` / `## ` headings outside code fences.
pub(super) fn top_sections(draft: &str) -> Vec<&str> {
    let mut open: Option<(char, usize)> = None;
    let mut out = Vec::new();
    for line in draft.lines() {
        match (open, fence(line)) {
            (None, Some((marker, len, _))) => open = Some((marker, len)),
            (Some((marker, len)), Some((m, l, info)))
                if m == marker && l >= len && info.is_empty() =>
            {
                open = None;
            }
            (None, None) => {
                if let Some(title) = line.strip_prefix("# ").or_else(|| line.strip_prefix("## ")) {
                    out.push(title.trim());
                }
            }
            _ => {}
        }
    }
    out
}

/// Splits `"§3.2 Persistence"` into `("3.2", "persistence")`.
fn section_key(raw: &str) -> (String, String) {
    let text = raw.trim().trim_start_matches(['#', '§', ' ']);
    let end = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let number = text[..end].trim_matches('.').to_string();
    let title = text[end..]
        .trim_start_matches([' ', ')', ':', '-', '—'])
        .trim()
        .to_lowercase();
    (number, title)
}

pub(super) fn substantive(draft: &str, checked: &[CheckedSection], min_coverage_pct: u8) -> bool {
    let sections = top_sections(draft);
    if sections.is_empty() {
        return !checked.is_empty();
    }
    let checked: Vec<_> = checked.iter().map(|c| section_key(&c.section)).collect();
    let covered = sections
        .iter()
        .filter(|section| {
            let (number, title) = section_key(section);
            checked.iter().any(|(n, t)| {
                let by_number =
                    !number.is_empty() && (*n == number || n.starts_with(&format!("{number}.")));
                by_number || (!title.is_empty() && *t == title)
            })
        })
        .count();
    (covered as u128) * 100 >= (sections.len() as u128) * u128::from(min_coverage_pct)
}
