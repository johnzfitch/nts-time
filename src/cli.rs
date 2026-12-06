//! Command-line options: parsing and validation, before anything touches the network or
//! the clock.

use std::collections::HashSet;

/// Default servers, one per independent operator ("group").
pub(crate) const DEFAULT_SERVERS: &[(&str, &str)] = &[
    ("time.cloudflare.com", "cloudflare"),
    ("nts.netnod.se", "netnod"),
    ("ptbtime1.ptb.de", "ptb"),
    ("nts.time.nl", "sidn"),
    ("virginia.time.system76.com", "system76"),
    ("nts.meta.com", "meta"),
    ("ntp1.wiktel.com", "wiktel"),
    ("time1.mbix.ca", "mbix"),
    ("time.internetuniverse.org", "internetuniverse"),
];

pub(crate) struct Config {
    pub(crate) apply: bool,
    pub(crate) servers: Vec<(String, String)>,
    pub(crate) samples: usize,
    pub(crate) min_agree: usize,
    pub(crate) max_offset: f64,
    pub(crate) step_threshold: f64,
    pub(crate) max_slew_ppm: f64,
    pub(crate) log: Option<String>,
}

pub(crate) fn usage() -> ! {
    eprintln!(
        "usage: nts-time [--apply] [--version] [--slew-test]\n\
         \x20               [--servers host=group,host=group,...] [--samples N]\n\
         \x20               [--min-agree N] [--max-offset SECS] [--step-threshold SECS]\n\
         \x20               [--max-slew-ppm PPM] [--log FILE.jsonl]\n\
         \x20      nts-time install [--servers host=group,...] [--interval MINUTES]\n\
         \x20                        [--keep-settings] [--replace-domain-time]\n\
         \x20      nts-time uninstall\n\
         Without --apply nothing on the clock is changed."
    );
    std::process::exit(64)
}

pub(crate) fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Config, String> {
    let mut c = Config {
        apply: false,
        servers: DEFAULT_SERVERS
            .iter()
            .map(|(h, g)| (h.to_string(), g.to_string()))
            .collect(),
        samples: 4,
        min_agree: 3,
        max_offset: 86_400.0,
        step_threshold: 0.128,
        max_slew_ppm: 500.0,
        log: None,
    };
    let mut args = args.into_iter();
    while let Some(a) = args.next() {
        let mut val = || args.next().ok_or_else(|| format!("missing value for {a}"));
        match a.as_str() {
            "--apply" => c.apply = true,
            "--servers" => {
                c.servers = val()?
                    .split(',')
                    .map(|s| match s.split_once('=') {
                        Some((h, g)) => {
                            (h.trim().to_ascii_lowercase(), g.trim().to_ascii_lowercase())
                        }
                        None => (s.trim().to_ascii_lowercase(), s.trim().to_ascii_lowercase()),
                    })
                    .collect()
            }
            "--samples" => c.samples = number(&val()?, &a)?,
            "--min-agree" => c.min_agree = number(&val()?, &a)?,
            "--max-offset" => c.max_offset = number(&val()?, &a)?,
            "--step-threshold" => c.step_threshold = number(&val()?, &a)?,
            "--max-slew-ppm" => c.max_slew_ppm = number(&val()?, &a)?,
            "--log" => c.log = Some(val()?),
            _ => return Err(format!("unknown or combined diagnostic option: {a}")),
        }
    }
    if let Some(log) = &c.log
        && crate::runlog::looks_like_archive(std::path::Path::new(log))
    {
        return Err(format!(
            "--log {log}: a name ending in -YYYY-MM.jsonl is how a closed-off month of another log is named, and that log's rotation would zip it away; choose another name"
        ));
    }
    if !(1..=8).contains(&c.samples) {
        return Err("--samples must be between 1 and 8".into());
    }
    if !c.max_offset.is_finite() || c.max_offset < 0.0 {
        return Err("--max-offset must be finite and nonnegative".into());
    }
    crate::clock::validate_settings(c.step_threshold, c.max_slew_ppm)?;
    let mut hosts = HashSet::new();
    let mut groups = HashSet::new();
    for (host, group) in &mut c.servers {
        *host = normalize_host(host)?;
        if !valid_group(group) {
            return Err(format!("invalid operator group: {group:?}"));
        }
        if !hosts.insert(host.clone()) {
            return Err(format!("duplicate server hostname: {host}"));
        }
        groups.insert(group.clone());
    }
    if c.min_agree == 0 || c.min_agree > groups.len() {
        return Err("--min-agree must be between 1 and the number of configured operators".into());
    }
    Ok(c)
}

/// Canonical form of a server name: no trailing dot, IP literals in their standard
/// spelling, and otherwise a DNS name made of letter-digit-hyphen labels.
pub(crate) fn normalize_host(host: &str) -> Result<String, String> {
    let host = host.strip_suffix('.').unwrap_or(host);
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(ip.to_string());
    }
    let valid_label = |label: &str| {
        let bytes = label.as_bytes();
        (1..=63).contains(&bytes.len())
            && bytes[0].is_ascii_alphanumeric()
            && bytes[bytes.len() - 1].is_ascii_alphanumeric()
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
    };
    if host.is_empty() || host.len() > 253 || !host.split('.').all(valid_label) {
        return Err(format!("invalid server hostname: {host:?}"));
    }
    Ok(host.to_string())
}

pub(crate) fn valid_group(group: &str) -> bool {
    !group.is_empty()
        && group
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-:".contains(&b))
}

pub(crate) fn number<T: std::str::FromStr>(value: &str, flag: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("invalid value for {flag}: {value:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_options_reject_nonfinite_and_unsafe_values() {
        for flag in ["--max-offset", "--step-threshold", "--max-slew-ppm"] {
            for value in ["NaN", "inf", "-inf", "1e999", "-1"] {
                assert!(
                    parse_args([flag.to_string(), value.to_string()]).is_err(),
                    "{flag} {value}"
                );
            }
        }
        for value in ["0", "500.001", "1000000"] {
            assert!(parse_args(["--max-slew-ppm".into(), value.into()]).is_err());
        }
        assert!(
            parse_args([
                "--max-offset".into(),
                "0".into(),
                "--step-threshold".into(),
                "0".into()
            ])
            .is_ok()
        );
        assert!(parse_args(["--max-slew-ppm".into(), "0.001".into()]).is_ok());
    }

    #[test]
    fn invalid_server_lists_and_quorums_are_rejected() {
        for servers in [
            "",
            ",",
            "a=",
            "=a",
            "a=x,,b=y",
            "a=x,",
            "a=x,a=y",
            "EXAMPLE.com=x,example.com.=y",
            "a...=x",
            "a=foo bar",
            "a\"=x",
            "a=x\" --log file",
        ] {
            assert!(
                parse_args([
                    "--min-agree".into(),
                    "1".into(),
                    "--servers".into(),
                    servers.into()
                ])
                .is_err(),
                "{servers:?}"
            );
        }
        assert!(parse_args(["--servers".into(), "a=x,b=x,c=y".into()]).is_err());
        let operators: HashSet<_> = DEFAULT_SERVERS.iter().map(|&(_, group)| group).collect();
        let too_many = (operators.len() + 1).to_string();
        for value in ["0", too_many.as_str()] {
            assert!(parse_args(["--min-agree".into(), value.into()]).is_err());
        }
        assert!(parse_args(["--min-agree".into(), operators.len().to_string()]).is_ok());
        for value in ["0", "9"] {
            assert!(parse_args(["--samples".into(), value.into()]).is_err());
        }
    }

    #[test]
    fn server_names_and_operator_groups_are_normalized() {
        let c = parse_args(["--servers".into(), "A.Example.=ONE, b=Two,::1=THREE".into()]).unwrap();
        assert_eq!(
            c.servers,
            vec![
                ("a.example".into(), "one".into()),
                ("b".into(), "two".into()),
                ("::1".into(), "three".into())
            ]
        );
        assert!(parse_args(["--servers".into(), "a=X,b=x,c=y".into()]).is_err());
    }

    #[test]
    fn diagnostic_options_cannot_be_combined_with_normal_run_flags() {
        assert!(parse_args(["--slew-test".into(), "--version".into()]).is_err());
        assert!(parse_args(["--apply".into(), "--slew-test".into()]).is_err());
        assert!(parse_args(["--samples".into()]).is_err());
    }
}
