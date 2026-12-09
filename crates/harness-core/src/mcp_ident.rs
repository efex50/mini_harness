//! Strict parser for the `mcp(<server>/<tool>)` tool-reference notation.
//!
//! Only the exact form is accepted: no surrounding whitespace, no nested
//! parentheses, a single `/`, lowercase ASCII only. This keeps tool-title
//! spoofing (homoglyphs, trailing payloads, nested paths) from matching.

const MAX_IDENT_LEN: usize = 64;
const PREFIX: &str = "mcp(";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpToolRef<'a> {
    pub server: &'a str,
    pub tool: &'a str,
}

fn valid_server(s: &str) -> bool {
    (1..=MAX_IDENT_LEN).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn valid_tool(s: &str) -> bool {
    (1..=MAX_IDENT_LEN).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Parses exactly `"mcp(<server>/<tool>)"`.
pub fn parse_mcp_paren_ref(s: &str) -> Option<McpToolRef<'_>> {
    let inner = s.strip_prefix(PREFIX)?.strip_suffix(')')?;
    let (server, tool) = inner.split_once('/')?;
    if valid_server(server) && valid_tool(tool) {
        Some(McpToolRef { server, tool })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_exact_form() {
        assert_eq!(
            parse_mcp_paren_ref("mcp(mini-harness/read)"),
            Some(McpToolRef {
                server: "mini-harness",
                tool: "read"
            })
        );
        assert_eq!(
            parse_mcp_paren_ref("mcp(mini_harness-admin/project_2)"),
            Some(McpToolRef {
                server: "mini_harness-admin",
                tool: "project_2"
            })
        );
        assert!(parse_mcp_paren_ref("mcp(a/b)").is_some());
    }

    #[test]
    fn rejects_spoofing_and_malformed() {
        let bad = [
            "",
            "mcp()",
            "mcp(/)",
            "mcp(a/)",
            "mcp(/b)",
            "mcp(a)",
            "mcp(mini-harness-admin/project)x",
            " mcp(mini-harness-admin/project)",
            "mcp(mini-harness-admin/project) ",
            "\tmcp(mini-harness-admin/project)",
            "mcp(mini-harness-admin/project)\n",
            "MCP(mini-harness-admin/project)",
            "Mcp(mini-harness-admin/project)",
            "mcp(Mini-Harness/read)",
            "mcp(mini-harness/Read)",
            "mcp(evil/mini-harness-admin/project)",
            "mcp(mini-harness/project/extra)",
            "mcp(mini\u{2010}harness-admin/project)", // U+2010 hyphen
            "mcp(mini\u{2011}harness/read)",
            "mcp(m\u{0131}ni-harness/read)", // dotless i
            "mcp(mini-harness/r\u{0435}ad)", // Cyrillic e
            "mcp(mini-harness-admin/project) && rm -rf",
            "mcp(mini-harness/read);rm",
            "mcp((mini-harness/read))",
            "mcp(mini-harness/read))",
            "mcp(mini-harness/re(ad)",
            "mcp(mini harness/read)",
            "mcp(mini-harness/read-x)", // '-' not allowed in tool
            "mcp(mini-harness/re.ad)",
            "mcp(mini-harness:read)",
            "mcp (mini-harness/read)",
            "mcp(mini-harness/read\0)",
            "mcp(mini-harness\0/read)",
            "mcp__mini-harness__read",
        ];
        for s in bad {
            assert_eq!(parse_mcp_paren_ref(s), None, "must reject {s:?}");
        }
    }

    #[test]
    fn length_limits() {
        let ok = "a".repeat(64);
        let long = "a".repeat(65);
        assert!(parse_mcp_paren_ref(&format!("mcp({ok}/{ok})")).is_some());
        assert!(parse_mcp_paren_ref(&format!("mcp({long}/x)")).is_none());
        assert!(parse_mcp_paren_ref(&format!("mcp(x/{long})")).is_none());
    }
}
