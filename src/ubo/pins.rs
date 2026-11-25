use crate::{config, upstream};

pub(crate) const RAW_GITHUB_BASE: &str = "https://raw.githubusercontent.com";
pub(crate) const UPSTREAM_URL: &str =
    "https://raw.githubusercontent.com/imputnet/helium-services/main/svc/ubo/lib/assets-info.ts";
const SOURCE_LIMIT: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UboPins {
    pub(crate) version_helium: String,
    pub(crate) version_vanilla: String,
    pub(crate) csum_helium: String,
    pub(crate) csum_vanilla: String,
}

impl UboPins {
    pub(crate) fn built_in() -> Self {
        Self {
            version_helium: config::VERSION_HELIUM.to_string(),
            version_vanilla: config::VERSION_VANILLA.to_string(),
            csum_helium: config::CSUM_HELIUM.to_string(),
            csum_vanilla: config::CSUM_VANILLA.to_string(),
        }
    }

    pub(crate) fn parse(source: &str) -> Result<Self, String> {
        let constant = |name: &str| {
            typescript_string_constant(source, name)
                .ok_or_else(|| format!("upstream uBO pin {name} is missing"))
        };
        let pins = Self {
            version_helium: constant("VERSION_HELIUM")?.to_string(),
            version_vanilla: constant("VERSION_VANILLA")?.to_string(),
            csum_helium: constant("CSUM_HELIUM")?.to_string(),
            csum_vanilla: constant("CSUM_VANILLA")?.to_string(),
        };
        for version in [&pins.version_helium, &pins.version_vanilla] {
            if !is_valid_tag(version) {
                return Err(format!(
                    "upstream uBO version {version:?} is not a valid tag"
                ));
            }
        }
        for checksum in [&pins.csum_helium, &pins.csum_vanilla] {
            if !is_sha256_hex(checksum) {
                return Err(format!(
                    "upstream uBO checksum {checksum:?} is not a SHA-256 hex digest"
                ));
            }
        }
        Ok(pins)
    }

    pub(crate) fn assets(&self, use_helium_assets: bool) -> (&'static str, &str, &str) {
        if use_helium_assets {
            ("imputnet/uBlock", &self.version_helium, &self.csum_helium)
        } else {
            ("gorhill/uBlock", &self.version_vanilla, &self.csum_vanilla)
        }
    }
}

pub(crate) fn assets_json_url(raw_base: &str, repo: &str, version: &str) -> String {
    format!("{raw_base}/{repo}/refs/tags/{version}/assets/assets.json")
}

pub(crate) async fn fetch(client: &reqwest::Client) -> Result<UboPins, String> {
    let response = upstream::checked_response(client.get(UPSTREAM_URL).send().await, "ubo_pins")
        .await
        .map_err(|_| "failed to fetch upstream uBO pins".to_string())?;
    let body = upstream::read_limited(response, SOURCE_LIMIT, "ubo_pins")
        .await
        .map_err(|_| "failed to read upstream uBO pins".to_string())?;
    let source =
        std::str::from_utf8(&body).map_err(|_| "uBO pin source is not UTF-8".to_string())?;
    UboPins::parse(source)
}

fn is_valid_tag(value: &str) -> bool {
    value.starts_with(|c: char| c.is_ascii_digit())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn typescript_string_constant<'a>(source: &'a str, name: &str) -> Option<&'a str> {
    let mut found = None;
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        offset += line.len();
        let declaration = line.trim_start();
        let declaration = declaration
            .strip_prefix("export ")
            .unwrap_or(declaration)
            .trim_start();
        let Some(after_name) = declaration
            .strip_prefix("const ")
            .map(str::trim_start)
            .and_then(|rest| rest.strip_prefix(name))
        else {
            continue;
        };
        if !after_name.starts_with(|c: char| c.is_whitespace() || matches!(c, '=' | ':')) {
            continue;
        }
        let value = string_initializer(&source[offset - after_name.len()..])?;
        if found.replace(value).is_some() {
            return None;
        }
    }
    found
}

fn string_initializer(declaration: &str) -> Option<&str> {
    let value = declaration.split_once('=')?.1.trim_start();
    let quote = value.as_bytes().first().copied()?;
    if !matches!(quote, b'\'' | b'\"') {
        return None;
    }
    let value = &value[1..];
    let end = value.as_bytes().iter().position(|byte| *byte == quote)?;
    Some(&value[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_upstream_assets_info() {
        let pins =
            UboPins::parse(include_str!("../../tests/fixtures/ubo-pins-current.ts")).unwrap();
        assert_eq!(pins.version_helium, "1.76.4");
        assert_eq!(pins.version_vanilla, "1.76.4");
        assert_eq!(
            pins.csum_vanilla,
            "e994253fe9987f987149bec99bf366e1e3636f166e6acf444bfe0702fc15cfcc"
        );
        assert_eq!(
            pins.assets(true),
            (
                "imputnet/uBlock",
                "1.76.4",
                "07fbdf20c9c1f5212ad6c55d2d7aea1980f4d093fc33e57bf019744dd9694dac"
            )
        );
    }

    #[test]
    fn rejects_malformed_upstream_pins() {
        assert!(
            UboPins::parse(include_str!("../../tests/fixtures/ubo-pins-malformed.ts")).is_err()
        );
        assert!(UboPins::parse("const VERSION_HELIUM = '1.0.0';").is_err());

        let current = include_str!("../../tests/fixtures/ubo-pins-current.ts");
        let duplicated = format!("{current}\nconst VERSION_HELIUM = '1.75.4';\n");
        assert!(UboPins::parse(&duplicated).is_err());
    }

    #[test]
    fn ignores_similar_and_commented_declarations() {
        let current = include_str!("../../tests/fixtures/ubo-pins-current.ts");
        let decoys = format!(
            "const VERSION_HELIUM_OLD = '1.75.4';\n// const VERSION_HELIUM = '1.75.4';\n{current}"
        );
        assert_eq!(UboPins::parse(&decoys).unwrap().version_helium, "1.76.4");
    }

    #[test]
    fn built_in_pins_are_well_formed() {
        let built_in = UboPins::built_in();
        let source = format!(
            "const VERSION_HELIUM = '{}';\nconst VERSION_VANILLA = '{}';\nconst CSUM_HELIUM = '{}';\nconst CSUM_VANILLA = '{}';\n",
            built_in.version_helium,
            built_in.version_vanilla,
            built_in.csum_helium,
            built_in.csum_vanilla
        );
        assert_eq!(UboPins::parse(&source).unwrap(), built_in);
    }
}
