//! Public hostnames of a project (multiple-hostnames spec, 2026-12-21).
//!
//! The one validation rule shared by the `rpi.toml` parser and the agent,
//! which cannot trust the client to have applied it.

/// A hostname held by one deploy key. The registry keeps a claim from the
/// start of the first deploy that declares the name until its route is gone,
/// so a dropped name is still known after a deploy that failed halfway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostnameClaim {
    pub hostname: String,
    /// The agent has applied this route at least once. An unrouted name may
    /// still belong to somebody else outside the registry.
    pub routed: bool,
}

/// RFC-1123-style check of one name, returning it lower-cased. Runs after
/// `${...}` substitution, so a raw branch name containing `/` is caught here
/// rather than producing an unroutable ingress rule. `*` is rejected like any
/// other illegal character: cloudflared accepts it only as a whole leading
/// label, which would capture every other site in the zone.
pub fn normalize_hostname(hostname: &str) -> Result<String, String> {
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    if hostname.len() > 253 || !hostname.split('.').all(label_ok) {
        let hint = if hostname.contains('*') {
            "; wildcards are not supported, list every hostname"
        } else {
            ""
        };
        return Err(format!(
            "invalid [ingress].hostname '{hostname}' (not a valid DNS hostname{hint})"
        ));
    }
    Ok(hostname.to_ascii_lowercase())
}

/// Normalizes a whole list, keeping its order (the first name is the primary
/// one) and rejecting duplicates.
pub fn normalize_hostnames(hostnames: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::with_capacity(hostnames.len());
    for hostname in hostnames {
        let name = normalize_hostname(hostname)?;
        if out.contains(&name) {
            return Err(format!("duplicate [ingress].hostname '{name}'"));
        }
        out.push(name);
    }
    Ok(out)
}

/// The one wording for "another key holds this name", used by the agent's
/// early check and by the registry's authoritative one.
pub fn held_by(hostname: &str, holder: &str) -> String {
    format!(
        "hostname '{hostname}' is already used by '{holder}' - drop it there and deploy, or remove '{holder}', before using it here"
    )
}

/// Names present in both lists, in the order of the first.
pub fn overlap(a: &[String], b: &[String]) -> Vec<String> {
    a.iter().filter(|name| b.contains(name)).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn lists_keep_order_and_are_lower_cased() {
        assert_eq!(
            normalize_hostnames(&names(&["Board.example.com", "a.example.com"])).unwrap(),
            names(&["board.example.com", "a.example.com"])
        );
        assert!(normalize_hostnames(&[]).unwrap().is_empty());
    }

    #[test]
    fn duplicates_are_rejected_regardless_of_case() {
        let err = normalize_hostnames(&names(&["a.example.com", "A.example.com"])).unwrap_err();
        assert!(err.contains("duplicate"), "{err}");
    }

    #[test]
    fn illegal_names_are_rejected() {
        for bad in ["", "a..b", "-a.example.com", "a/b.example.com", "a.com."] {
            assert!(normalize_hostname(bad).is_err(), "{bad}");
        }
        for wild in ["*.example.com", "board-*.example.com"] {
            let err = normalize_hostname(wild).unwrap_err();
            assert!(err.contains("wildcards are not supported"), "{err}");
        }
    }

    #[test]
    fn overlap_finds_secondary_names() {
        assert_eq!(
            overlap(&names(&["x", "b"]), &names(&["a", "b"])),
            names(&["b"])
        );
    }
}
