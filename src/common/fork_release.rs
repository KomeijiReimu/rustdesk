use hbb_common::{anyhow::anyhow, bail, ResultType};
use serde_derive::Deserialize;

pub(super) const LATEST_URL: &str =
    "https://api.github.com/repos/KomeijiReimu/rustdesk/releases/latest";
pub(crate) const RELEASES_URL: &str = "https://github.com/KomeijiReimu/rustdesk/releases";

// Compare components separately: the tenth fork build must not sort as the next upstream patch.
fn version(tag: &str) -> ResultType<[u16; 4]> {
    let display = tag.strip_prefix('v').unwrap_or(tag);
    let (base, build) = display.split_once('-').unwrap_or((display, "0"));
    let parts: Vec<_> = base.split('.').chain([build]).collect();
    let mut numbers = [0; 4];
    if parts.len() != numbers.len() {
        bail!("Invalid fork release tag: {tag}");
    }
    for (number, part) in numbers.iter_mut().zip(parts) {
        if !part.bytes().all(|b| b.is_ascii_digit()) {
            bail!("Invalid fork release tag: {tag}");
        }
        *number = part.parse()?;
    }
    if numbers[..3] == [0; 3] {
        bail!("Invalid fork release tag: {tag}");
    }
    Ok(numbers)
}

pub(crate) fn release_id_from_update_url(url: &str) -> ResultType<&str> {
    let tag = url
        .strip_suffix('/')
        .unwrap_or(url)
        .strip_prefix(RELEASES_URL)
        .and_then(|path| path.strip_prefix("/tag/"))
        .ok_or_else(|| anyhow!("Not a fork release page: {url}"))?;
    version(tag)?;
    Ok(tag)
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
}

#[derive(Deserialize)]
pub(super) struct ForkRelease {
    tag_name: String,
    pub html_url: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<ReleaseAsset>,
}

impl ForkRelease {
    pub fn newer_than(bytes: &[u8], installed: &str) -> ResultType<Option<Self>> {
        let release: Self = serde_json::from_slice(bytes)?;
        if release.draft
            || release.prerelease
            || release.html_url != format!("{RELEASES_URL}/tag/{}", release.tag_name)
        {
            bail!("Not a published fork release: {}", release.html_url);
        }
        Ok((version(&release.tag_name)? > version(installed)?).then_some(release))
    }

    pub fn has_metadata_sidecars(&self) -> bool {
        ["rustdesk-update.json", "rustdesk-update.json.sig"]
            .iter()
            .all(|name| self.assets.iter().any(|asset| asset.name == *name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fork_update_uses_numeric_base_and_build() {
        let tag = "1.5.5-10";
        let release = json!({
            "tag_name": tag, "html_url": format!("{RELEASES_URL}/tag/{tag}"),
            "draft": false, "prerelease": false, "assets": [],
        });
        let bytes = serde_json::to_vec(&release).unwrap();
        for installed in ["1.4.99-999", "1.5.5", "v1.5.5-2"] {
            assert!(ForkRelease::newer_than(&bytes, installed)
                .unwrap()
                .is_some());
        }
        for installed in [tag, "1.5.5-11", "1.5.6", "1.6.0-1", "2.0.0"] {
            assert!(ForkRelease::newer_than(&bytes, installed)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn fork_update_requires_published_matching_release_and_both_sidecars() {
        let mut release = json!({
            "tag_name": "1.5.5-2", "html_url": format!("{RELEASES_URL}/tag/1.5.5-2"),
            "draft": false, "prerelease": false, "assets": [{"name": "rustdesk-update.json"}],
        });
        let check = |data: &serde_json::Value| {
            ForkRelease::newer_than(&serde_json::to_vec(data).unwrap(), "1.5.5-1")
        };
        assert!(!check(&release).unwrap().unwrap().has_metadata_sidecars());
        release["assets"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"rustdesk-update.json.sig"}));
        assert!(check(&release).unwrap().unwrap().has_metadata_sidecars());
        for (key, value) in [
            ("draft", json!(true)),
            ("prerelease", json!(true)),
            ("tag_name", json!("1.5.5-3")),
            (
                "html_url",
                json!("https://github.com/rustdesk/rustdesk/releases/tag/1.5.5-2"),
            ),
        ] {
            let mut invalid = release.clone();
            invalid[key] = value;
            assert!(check(&invalid).is_err());
        }
        for tag in ["nightly", "1.5.5-rc1", "1.5.5-2/extra"] {
            release["tag_name"] = json!(tag);
            release["html_url"] = json!(format!("{RELEASES_URL}/tag/{tag}"));
            assert!(check(&release).is_err());
        }
    }
}
