const MAX_ARGS: usize = 32;
const MAX_ARG_CHARS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Apply {
    Start,
    Switch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Buttons {
    /// The start or switch button, whichever applies, or none if disabled.
    pub apply: Option<Apply>,
    pub stop: bool,
    pub restore: bool,
}

/// `scx_loader` reports `"unknown"` (or nothing) when no scheduler runs.
#[must_use]
pub fn is_running(current: &str) -> bool {
    !current.is_empty() && current != "unknown"
}

/// Which buttons are live. `selected` is the scheduler and mode picked in the
/// panel; picking what already runs changes nothing, so `Switch` stays off.
#[must_use]
pub fn buttons(
    connected: bool,
    busy: bool,
    current: &str,
    current_mode: u32,
    selected: Option<(&str, u32)>,
) -> Buttons {
    if !connected || busy {
        return Buttons {
            apply: None,
            stop: false,
            restore: false,
        };
    }
    let running = is_running(current);
    let apply = match selected {
        Some(_) if !running => Some(Apply::Start),
        Some((name, mode)) if name != current || mode != current_mode => Some(Apply::Switch),
        _ => None,
    };
    Buttons {
        apply,
        stop: running,
        restore: true,
    }
}

/// One argument per line. These go to a root service behind a password prompt,
/// so keep them plain: bounded count and length, no empty or control-char entries.
///
/// # Errors
/// The first problem found, worded for the form.
pub fn parse_args(text: &str) -> Result<Vec<String>, String> {
    let args: Vec<String> = text.lines().map(|l| l.trim().to_owned()).collect();
    if args.len() > MAX_ARGS {
        return Err(format!("at most {MAX_ARGS} arguments"));
    }
    for (i, a) in args.iter().enumerate() {
        let n = i + 1;
        if a.is_empty() {
            return Err(format!("argument {n} is empty"));
        }
        if a.chars().count() > MAX_ARG_CHARS {
            return Err(format!(
                "argument {n} is longer than {MAX_ARG_CHARS} characters"
            ));
        }
        if a.chars().any(char::is_control) {
            return Err(format!("argument {n} has a control character"));
        }
    }
    Ok(args)
}

/// `Cancelled` and `NotAuthorized` come from polkit, the rest from the bus.
#[must_use]
pub fn is_auth_error(name: &str) -> bool {
    matches!(
        name,
        "org.freedesktop.DBus.Error.AccessDenied"
            | "org.freedesktop.DBus.Error.AuthFailed"
            | "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired"
    ) || name.starts_with("org.freedesktop.PolicyKit1.Error.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(connected: bool, busy: bool, cur: &str, mode: u32, sel: Option<(&str, u32)>) -> Buttons {
        buttons(connected, busy, cur, mode, sel)
    }

    #[test]
    fn nothing_runs_offers_start() {
        for cur in ["unknown", ""] {
            let r = b(true, false, cur, 0, Some(("scx_lavd", 1)));
            assert_eq!(r.apply, Some(Apply::Start));
            assert!(!r.stop);
            assert!(r.restore);
        }
    }

    #[test]
    fn running_offers_switch_and_stop() {
        let r = b(true, false, "scx_bpfland", 0, Some(("scx_lavd", 0)));
        assert_eq!(r.apply, Some(Apply::Switch));
        assert!(r.stop);
        assert_eq!(
            b(true, false, "scx_lavd", 0, Some(("scx_lavd", 2))).apply,
            Some(Apply::Switch)
        );
    }

    #[test]
    fn picking_what_runs_is_a_noop() {
        assert_eq!(
            b(true, false, "scx_lavd", 2, Some(("scx_lavd", 2))).apply,
            None
        );
    }

    #[test]
    fn no_selection_has_no_apply() {
        assert_eq!(b(true, false, "unknown", 0, None).apply, None);
        assert_eq!(b(true, false, "scx_lavd", 0, None).apply, None);
    }

    #[test]
    fn disconnected_or_busy_disables_everything() {
        let off = Buttons {
            apply: None,
            stop: false,
            restore: false,
        };
        assert_eq!(b(false, false, "scx_lavd", 0, Some(("scx_x", 0))), off);
        assert_eq!(b(true, true, "scx_lavd", 0, Some(("scx_x", 0))), off);
    }

    #[test]
    fn args_parse_one_per_line() {
        assert_eq!(parse_args(""), Ok(vec![]));
        assert_eq!(
            parse_args("--a\n -b 1 \n"),
            Ok(vec!["--a".into(), "-b 1".into()])
        );
    }

    #[test]
    fn args_reject_empty_long_many_and_control() {
        assert!(parse_args("a\n\nb").unwrap_err().contains("argument 2"));
        assert!(parse_args("a\n   \n").unwrap_err().contains("argument 2"));
        assert!(parse_args(&"x".repeat(MAX_ARG_CHARS + 1)).is_err());
        assert!(parse_args(&"x".repeat(MAX_ARG_CHARS)).is_ok());
        assert!(parse_args("a\u{1b}[0m").is_err());
        let many = vec!["a"; MAX_ARGS + 1].join("\n");
        assert!(parse_args(&many).is_err());
        assert!(parse_args(&vec!["a"; MAX_ARGS].join("\n")).is_ok());
    }

    #[test]
    fn auth_errors_are_recognised() {
        assert!(is_auth_error("org.freedesktop.DBus.Error.AccessDenied"));
        assert!(is_auth_error(
            "org.freedesktop.PolicyKit1.Error.NotAuthorized"
        ));
        assert!(!is_auth_error("org.freedesktop.DBus.Error.UnknownMethod"));
    }
}
