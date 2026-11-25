use std::env;

use url::Url;

use crate::{
    error::ServiceError,
    ubo::pins::{UboPins, assets_json_url},
};

pub(crate) const VERSION_HELIUM: &str = "1.76.4";
pub(crate) const VERSION_VANILLA: &str = "1.76.4";
pub(crate) const CSUM_HELIUM: &str =
    "07fbdf20c9c1f5212ad6c55d2d7aea1980f4d093fc33e57bf019744dd9694dac";
pub(crate) const CSUM_VANILLA: &str =
    "e994253fe9987f987149bec99bf366e1e3636f166e6acf444bfe0702fc15cfcc";
const DEFAULT_BIND_ADDR: &str = "0.0.0.0:8000";
const DEFAULT_HEALTHCHECK_URL: &str = "http://127.0.0.1:8000/readyz";

#[derive(Clone)]
pub struct Config {
    pub(crate) base_url: Url,
    pub(crate) use_helium_assets: bool,
    pub(crate) custom_assets_url: Option<Url>,
    pub(crate) custom_assets_checksum: Option<String>,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let base_url = env::var("UBO_PROXY_BASE_URL")
            .map_err(|_| "env UBO_PROXY_BASE_URL is missing".to_string())
            .and_then(|value| Url::parse(&value).map_err(|err| err.to_string()))?;
        let use_helium_assets = !env_bool("UBO_USE_ORIGINAL_UBLOCK_ASSETS");
        let custom_assets_url = match env::var("UBO_ASSETS_JSON_URL")
            .ok()
            .filter(|value| !value.is_empty())
        {
            Some(value) => Some(Url::parse(&value).map_err(|err| err.to_string())?),
            None => None,
        };
        let custom_assets_checksum = env::var("UBO_ASSETS_JSON_SHA256")
            .ok()
            .filter(|value| !value.is_empty());

        let config = Self {
            base_url,
            use_helium_assets,
            custom_assets_url,
            custom_assets_checksum,
        };
        config.validate()?;
        Ok(config)
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if !self.use_helium_assets && self.custom_assets_checksum.is_some() {
            return Err(
                "USE_ORIGINAL_UBLOCK_ASSETS and UBO_ASSETS_JSON_* cannot be set at the same time"
                    .to_string(),
            );
        }

        if self.custom_assets_url.is_some() != self.custom_assets_checksum.is_some() {
            return Err(
                "one of UBO_ASSETS_JSON_{URL,SHA256} is defined, but otheris missing".to_string(),
            );
        }

        Ok(())
    }

    pub(crate) fn uses_custom_assets(&self) -> bool {
        self.custom_assets_url.is_some()
    }

    pub(crate) fn assets_source(
        &self,
        pins: &UboPins,
        raw_base: &str,
    ) -> Result<(Url, String), ServiceError> {
        if let (Some(url), Some(checksum)) = (&self.custom_assets_url, &self.custom_assets_checksum)
        {
            return Ok((url.clone(), checksum.clone()));
        }

        let (repo, version, checksum) = pins.assets(self.use_helium_assets);
        let url = Url::parse(&assets_json_url(raw_base, repo, version))
            .map_err(ServiceError::internal)?;
        Ok((url, checksum.to_string()))
    }
}

pub fn load_dotenv() {
    let _ = dotenvy::dotenv();
}

pub fn bind_addr() -> String {
    env_string("HELIUM_BIND_ADDR", DEFAULT_BIND_ADDR)
}

pub fn healthcheck_url() -> String {
    env_string("HELIUM_HEALTHCHECK_URL", DEFAULT_HEALTHCHECK_URL)
}

fn env_bool(name: &str) -> bool {
    let value = env::var(name).unwrap_or_default().to_lowercase();
    matches!(value.as_str(), "true" | "yes" | "on" | "t" | "y" | "1")
}

fn env_string(name: &str, default: &str) -> String {
    env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ubo::pins::RAW_GITHUB_BASE;

    #[test]
    fn config_rejects_partial_custom_assets() {
        let config = Config {
            base_url: Url::parse("http://localhost:8000/").unwrap(),
            use_helium_assets: true,
            custom_assets_url: Some(Url::parse("http://localhost/assets.json").unwrap()),
            custom_assets_checksum: None,
        };

        assert!(config.validate().is_err());
    }

    #[test]
    fn built_in_assets_follow_active_pins() {
        let pins = UboPins::built_in();
        for (use_helium_assets, repo, version, checksum) in [
            (true, "imputnet/uBlock", VERSION_HELIUM, CSUM_HELIUM),
            (false, "gorhill/uBlock", VERSION_VANILLA, CSUM_VANILLA),
        ] {
            let config = Config {
                base_url: Url::parse("http://localhost:8000/").unwrap(),
                use_helium_assets,
                custom_assets_url: None,
                custom_assets_checksum: None,
            };

            let (url, actual_checksum) = config.assets_source(&pins, RAW_GITHUB_BASE).unwrap();
            assert_eq!(
                url.as_str(),
                format!(
                    "https://raw.githubusercontent.com/{repo}/refs/tags/{version}/assets/assets.json"
                )
            );
            assert_eq!(actual_checksum, checksum);
        }
    }
}
