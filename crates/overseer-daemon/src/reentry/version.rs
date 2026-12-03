//! The Claude Code version Overseer was tested against, and the warning a
//! card gives when a slot runs one far from it.

/// The release Overseer's hooks, settings and screen reading were last
/// checked against.
pub const TESTED: (u32, u32, u32) = (2, 1, 335);

/// How many patch releases past [`TESTED`] still count as close. Claude
/// Code ships often, and most releases change nothing Overseer reads.
pub const NEWER_BY: u32 = 20;

/// `major.minor.patch` from a version string such as `2.1.335`, ignoring
/// anything after the patch (`2.1.335-beta`, `2.1.335 (Claude Code)`).
pub fn parse(version: &str) -> Option<(u32, u32, u32)> {
    let mut parts = version.trim().splitn(3, '.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let rest = parts.next()?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    Some((major, minor, digits.parse().ok()?))
}

fn shown((a, b, c): (u32, u32, u32)) -> String {
    format!("{a}.{b}.{c}")
}

/// The card's warning for a slot running `version`, or `None` when it is
/// close enough to [`TESTED`] or cannot be read.
pub fn note(version: &str) -> Option<String> {
    let v = parse(version)?;
    let tested = shown(TESTED);
    if v < TESTED {
        return Some(format!(
            "Claude Code {} is older than {tested}, the version Overseer was tested with. \
Some of its features may not work; update Claude Code.",
            shown(v)
        ));
    }
    let far = (v.0, v.1) != (TESTED.0, TESTED.1) || v.2 > TESTED.2 + NEWER_BY;
    far.then(|| {
        format!(
            "Claude Code {} is much newer than {tested}, the version Overseer was tested with. \
If something on the board looks wrong, this may be why.",
            shown(v)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_past_a_suffix() {
        assert_eq!(parse("2.1.335"), Some((2, 1, 335)));
        assert_eq!(parse("2.1.335-beta.1"), Some((2, 1, 335)));
        assert_eq!(parse(" 2.1.340 (Claude Code)"), Some((2, 1, 340)));
        assert_eq!(parse("2.1"), None);
        assert_eq!(parse("two.1.3"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn only_an_older_or_much_newer_version_warns() {
        assert_eq!(note("2.1.335"), None);
        assert_eq!(note(&format!("2.1.{}", 335 + NEWER_BY)), None);
        let old = note("2.1.334").unwrap();
        assert!(old.contains("2.1.334 is older than 2.1.335"), "{old}");
        let new = note(&format!("2.1.{}", 336 + NEWER_BY)).unwrap();
        assert!(new.contains("much newer than 2.1.335"), "{new}");
        assert!(note("2.2.0").unwrap().contains("much newer"));
        assert!(note("3.0.0").unwrap().contains("much newer"));
        assert!(note("1.9.999").unwrap().contains("older"));
        assert_eq!(note("unknown"), None);
    }
}
