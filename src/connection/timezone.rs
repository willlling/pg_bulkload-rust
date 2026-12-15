use anyhow::{Result, anyhow, ensure};
use postgres::Client;

// Keep dry runs independent of both the database and local tzdata.
#[derive(Clone)]
pub(super) struct Parser;

impl clap::builder::TypedValueParser for Parser {
    type Value = String;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        _: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<String, clap::Error> {
        // Avoid echoing untrusted control characters in clap diagnostics.
        value
            .to_str()
            .filter(|s| valid(s))
            .map(str::to_owned)
            .ok_or_else(|| {
                clap::Error::raw(
                    clap::error::ErrorKind::ValueValidation,
                    "--timezone expects UTC or an IANA name such as America/New_York\n",
                )
                .with_cmd(cmd)
            })
    }
}

fn valid(name: &str) -> bool {
    name == "UTC"
        || (name.len() <= 255
            && name.contains('/')
            && !name.starts_with("posix/")
            && !name.starts_with("right/")
            && name.split('/').all(|part| {
                part.starts_with(|c: char| c.is_ascii_alphabetic())
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_+-".contains(&c))
            }))
}

pub(super) fn apply(client: &mut Client, zone: &str) -> Result<()> {
    // SET also accepts POSIX specifications and numeric offsets. Require a
    // catalog match before changing this dedicated connection's session.
    let row = client
        .query_opt(
            "SELECT pg_catalog.set_config('TimeZone', name, false)
             FROM pg_catalog.pg_timezone_names WHERE name COLLATE \"C\" = $1",
            &[&zone],
        )
        .map_err(|_| anyhow!("could not set --timezone on import session"))?
        .ok_or_else(|| anyhow!("unknown --timezone name on this server"))?;
    let actual = client
        .query_one("SHOW TimeZone", &[])
        .map_err(|_| anyhow!("could not verify --timezone on import session"))?;
    ensure!(
        row.get::<_, &str>(0) == zone && actual.get::<_, &str>(0) == zone,
        "import session did not retain requested --timezone"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syntax_only() {
        for zone in [
            "UTC",
            "America/Argentina/Buenos_Aires",
            "Etc/GMT+5",
            "Unknown/City",
        ] {
            assert!(valid(zone));
        }
        for zone in [
            "",
            "PST",
            "UTC+8",
            "+08:00",
            "Asia//Tokyo",
            "../UTC",
            "Asia/Tokyo\n",
            "Asia/To\0kyo",
            "Asia/To\tkyo",
            "Etc/UTC';--",
            "right/UTC",
            "posix/UTC",
        ] {
            assert!(!valid(zone));
        }
    }
}
