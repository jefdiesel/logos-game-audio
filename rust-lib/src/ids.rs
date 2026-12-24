//! Sound ids and client names.
//!
//! An id is `<client>:<name>`: the client is 1-16 of `a-z 0-9 _ -`, the name 1-128 of
//! `A-Z a-z 0-9 : _ . -` (so a name may itself contain colons; the client ends at the first one).

pub const MAX_CLIENT: usize = 16;
pub const MAX_NAME: usize = 128;

/// A valid client name.
pub fn valid_client(client: &str) -> bool {
    !client.is_empty()
        && client.len() <= MAX_CLIENT
        && client.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b':' | b'_' | b'.' | b'-'))
}

/// Splits a valid id into its client and name; None for a bad id.
pub fn parse_id(id: &str) -> Option<(&str, &str)> {
    let colon = id.find(':')?;
    let (client, name) = (&id[..colon], &id[colon + 1..]);
    if valid_client(client) && valid_name(name) {
        Some((client, name))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn good_ids() {
        assert_eq!(parse_id("lns:jump"), Some(("lns", "jump")));
        assert_eq!(parse_id("level_builder:sfx.coin-2"), Some(("level_builder", "sfx.coin-2")));
        assert_eq!(parse_id("a:b:c"), Some(("a", "b:c")));
        assert_eq!(parse_id("0123456789abcdef:X"), Some(("0123456789abcdef", "X")));
        let long = format!("c:{}", "N".repeat(128));
        assert!(parse_id(&long).is_some());
    }

    #[test]
    fn bad_ids() {
        for id in [
            "", ":", "lns", "lns:", ":jump", "LNS:jump", "l ns:jump", "lns:ju mp", "lns:jump/1", "lns:é",
            "0123456789abcdefg:x", "lns:\u{0}", "lns:jump\n", "../x:y", "a.b:c",
        ] {
            assert_eq!(parse_id(id), None, "{id:?} must be refused");
        }
        let long = format!("c:{}", "N".repeat(129));
        assert_eq!(parse_id(&long), None);
    }

    #[test]
    fn clients() {
        assert!(valid_client("lns"));
        assert!(valid_client("a-b_c9"));
        assert!(!valid_client(""));
        assert!(!valid_client("Lns"));
        assert!(!valid_client("lns:x"));
        assert!(!valid_client(&"a".repeat(17)));
    }
}
