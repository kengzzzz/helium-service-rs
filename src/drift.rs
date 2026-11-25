use std::{io::Cursor, path::Path};

use bytes::Bytes;
use flate2::read::GzDecoder;

use crate::{
    bangs, dict,
    ubo::{
        pins::{self, UboPins},
        tags::sha256_hex,
    },
    upstream,
};

const UBO_ASSETS_LIMIT: usize = 4 * 1024 * 1024;

pub async fn check_upstream_compatibility() -> Result<(), String> {
    let client = upstream::metadata_client()?;

    let pins = pins::fetch(&client).await?;
    for use_helium_assets in [true, false] {
        let (repo, version, checksum) = pins.assets(use_helium_assets);
        let assets = fetch(
            &client,
            &pins::assets_json_url(pins::RAW_GITHUB_BASE, repo, version),
            UBO_ASSETS_LIMIT,
            "drift_ubo_assets",
        )
        .await?;
        validate_published_checksum(repo, version, &assets, checksum)?;
    }
    if pins != UboPins::built_in() {
        println!(
            "note: built-in uBO fallback pins differ from upstream; the service follows upstream at runtime"
        );
    }

    let upstream_bangs = fetch(
        &client,
        bangs::UPSTREAM_URL,
        bangs::BANGS_LIMIT,
        "drift_bangs",
    )
    .await?;
    bangs::validate(&upstream_bangs).map_err(|err| format!("bangs drift: upstream {err}"))?;
    if upstream_bangs != bangs::EMBEDDED_BANGS.as_bytes() {
        println!(
            "note: embedded bangs.json fallback differs from upstream; the service follows upstream at runtime"
        );
    }

    let dictionary = fetch(
        &client,
        dict::DEFAULT_TARBALL_URL,
        dict::TARBALL_LIMIT,
        "drift_dictionary",
    )
    .await?;
    validate_dictionary_archive(&dictionary)?;

    println!("upstream uBO pins, bangs and dictionary are usable");
    Ok(())
}

async fn fetch(
    client: &reqwest::Client,
    url: &str,
    limit: usize,
    category: &'static str,
) -> Result<Bytes, String> {
    let response = upstream::checked_response(client.get(url).send().await, category)
        .await
        .map_err(|_| format!("failed to fetch {category}"))?;
    upstream::read_limited(response, limit, category)
        .await
        .map_err(|_| format!("failed to read {category}"))
}

fn validate_published_checksum(
    repo: &str,
    version: &str,
    source: &[u8],
    expected: &str,
) -> Result<(), String> {
    let actual = sha256_hex(source);
    if actual != expected {
        return Err(format!(
            "uBO pin drift: upstream publishes {expected} for {repo}@{version}, but its assets.json hashes to {actual}"
        ));
    }
    Ok(())
}

fn validate_dictionary_archive(archive: &[u8]) -> Result<(), String> {
    let decoder = GzDecoder::new(Cursor::new(archive));
    let mut archive = tar::Archive::new(decoder);
    let mut paths = Vec::new();
    for entry in archive.entries().map_err(|err| err.to_string())? {
        let entry = entry.map_err(|err| err.to_string())?;
        paths.push(entry.path().map_err(|err| err.to_string())?.into_owned());
    }
    validate_dictionary_paths(&paths)
}

fn validate_dictionary_paths(paths: &[impl AsRef<Path>]) -> Result<(), String> {
    if paths
        .iter()
        .any(|path| path.as_ref() == Path::new(dict::REQUIRED_DICTIONARY))
    {
        Ok(())
    } else {
        Err(format!(
            "dictionary drift: pinned archive is missing {}",
            dict::REQUIRED_DICTIONARY
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_checksum_must_match_tagged_assets() {
        let assets = b"current assets";
        validate_published_checksum("imputnet/uBlock", "1.0.0", assets, &sha256_hex(assets))
            .unwrap();
        assert!(
            validate_published_checksum("imputnet/uBlock", "1.0.0", b"other", &sha256_hex(assets))
                .is_err()
        );
    }

    #[test]
    fn dictionary_archive_must_contain_required_file() {
        let current = include_str!("../tests/fixtures/dictionary-files-current.txt")
            .lines()
            .collect::<Vec<_>>();
        validate_dictionary_paths(&current).unwrap();
        let stale = include_str!("../tests/fixtures/dictionary-files-stale.txt")
            .lines()
            .collect::<Vec<_>>();
        assert!(validate_dictionary_paths(&stale).is_err());
    }
}
