use crate::errors::{ApiError, Result};
use serde::Deserialize;
use std::{collections::BTreeMap, sync::LazyLock};

const REPOSITORY: &str = "solanafoundation/solana-verifiable-build";

#[derive(Deserialize)]
struct Allowlist {
    #[cfg(test)]
    solana_verify_version: String,
    images: BTreeMap<String, String>,
    legacy_image: String,
}

// Generated from the pinned verifier release by scripts/update_build_images.py.
static ALLOWLIST: LazyLock<Allowlist> = LazyLock::new(|| {
    serde_json::from_str(include_str!("image_allowlist.json")).expect("valid build-image allowlist")
});

pub(super) fn resolve(image: &str) -> Result<String> {
    let allowlist = &*ALLOWLIST;
    let image = image.strip_prefix("docker.io/").unwrap_or(image);
    if image == allowlist.legacy_image {
        return Ok(image.into());
    }
    if let Some(suffix) = image.strip_prefix(REPOSITORY) {
        let digest = match suffix.split_once('@') {
            Some(("", digest)) => allowlist.images.values().find(|d| d.as_str() == digest),
            Some((tag, digest)) => tag
                .strip_prefix(':')
                .and_then(|version| allowlist.images.get(version))
                .filter(|approved| approved.as_str() == digest),
            None => suffix
                .strip_prefix(':')
                .and_then(|version| allowlist.images.get(version)),
        };
        if let Some(digest) = digest {
            return Ok(format!("{REPOSITORY}@{digest}"));
        }
    }
    Err(ApiError::BadRequest(
        "Build image is not approved; use a supported official version or an approved image digest, or remove --base-image / -b to use the default toolchain image.".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:6468b89ae21d87b8eb002f894ac3f3442dbd8bcf5ea93414051e96e00d03b5ab";

    #[test]
    fn resolves_official_versions_and_digests_to_the_same_immutable_image() {
        let expected = format!("{REPOSITORY}@{DIGEST}");
        for image in [
            format!("{REPOSITORY}:4.1.0"),
            format!("docker.io/{REPOSITORY}:4.1.0"),
            expected.clone(),
            format!("{REPOSITORY}:4.1.0@{DIGEST}"),
        ] {
            assert_eq!(resolve(&image).unwrap(), expected);
        }
    }

    #[test]
    fn rejects_unknown_images_and_misleading_names() {
        for image in [
            String::new(),
            "4.1.0".into(),
            format!("{REPOSITORY}:latest"),
            format!("{REPOSITORY}:999.0.0"),
            format!("{REPOSITORY}:4.1.1@{DIGEST}"),
            format!("{REPOSITORY}@sha256:{}", "a".repeat(64)),
            format!("attacker/build@{DIGEST}"),
            format!("{REPOSITORY}-fake:4.1.0"),
            format!("evil.example/{REPOSITORY}:4.1.0"),
        ] {
            assert!(
                matches!(resolve(&image), Err(ApiError::BadRequest(_))),
                "accepted {image}"
            );
        }
    }

    #[test]
    fn allowlist_matches_the_pinned_verifier_release() {
        let expected = format!("SOLANA_VERIFY={}", ALLOWLIST.solana_verify_version);
        assert!(
            include_str!("../../install-verify.sh")
                .lines()
                .any(|line| line == expected),
            "Run python3 scripts/update_build_images.py after changing the verifier pin"
        );
    }

    #[test]
    fn all_release_images_are_valid() {
        assert!(!ALLOWLIST.images.is_empty());
        for (version, digest) in &ALLOWLIST.images {
            assert_eq!(digest.len(), 71);
            assert!(digest.starts_with("sha256:"));
            assert!(digest[7..].bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!(
                resolve(&format!("{REPOSITORY}:{version}")).unwrap(),
                format!("{REPOSITORY}@{digest}")
            );
        }
        assert_eq!(
            resolve(&ALLOWLIST.legacy_image).unwrap(),
            ALLOWLIST.legacy_image
        );
    }
}
