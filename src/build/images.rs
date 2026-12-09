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

const OTTERSEC_ANCHOR: &str = "quay.io/ottersec/anchor";

fn is_trusted_for_new_builds(image: &str) -> bool {
    image.starts_with("solanafoundation/")
        || image == OTTERSEC_ANCHOR
        || image.starts_with("quay.io/ottersec/anchor:")
        || image.starts_with("quay.io/ottersec/anchor@")
}

/// Suffix after `REPOSITORY` when this is a verifiable-build ref (`""`, `:tag`,
/// `@digest`, or `:tag@digest`). Rejects lookalikes like `{REPOSITORY}-fake`.
fn verifiable_build_suffix(image: &str) -> Option<&str> {
    if image == REPOSITORY {
        return Some("");
    }
    let rest = image.strip_prefix(REPOSITORY)?;
    (rest.starts_with(':') || rest.starts_with('@')).then_some(rest)
}

/// Resolves a PDA `--base-image` for a **new** hosted build.
///
/// - `solana-verifiable-build` refs must match the pinned `IMAGE_MAP` (tag and/or
///   digest); unknowns and mismatches are rejected — no org-trust fallthrough.
/// - Other `solanafoundation/*` and `quay.io/ottersec/anchor` images are accepted as given.
/// - Historical status is not filtered by image; this gate is admit-only.
pub(super) fn resolve(image: &str) -> Result<String> {
    let allowlist = &*ALLOWLIST;
    let image = image.strip_prefix("docker.io/").unwrap_or(image);
    if image == allowlist.legacy_image {
        return Ok(image.into());
    }
    if let Some(suffix) = verifiable_build_suffix(image) {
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
        return match digest {
            Some(digest) => Ok(format!("{REPOSITORY}@{digest}")),
            None => Err(ApiError::BadRequest(
                "Build image is not approved; use a supported solana-verifiable-build version or approved digest, a solanafoundation image, quay.io/ottersec/anchor, or remove --base-image / -b to use the default toolchain image.".into(),
            )),
        };
    }
    if is_trusted_for_new_builds(image) {
        return Ok(image.into());
    }
    Err(ApiError::BadRequest(
        "Build image is not approved; use a solanafoundation image or quay.io/ottersec/anchor, or remove --base-image / -b to use the default toolchain image.".into(),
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
    fn accepts_trusted_org_images_for_new_builds() {
        for image in [
            "solanafoundation/anchor:v0.31.1".into(),
            "docker.io/solanafoundation/anchor:v0.32.1".into(),
            "quay.io/ottersec/anchor:v1.2.2".into(),
            format!("{OTTERSEC_ANCHOR}@{DIGEST}"),
            format!("{REPOSITORY}-extra:4.1.0"),
        ] {
            let resolved = resolve(&image).unwrap();
            assert!(!resolved.starts_with("docker.io/"), "{image}");
        }
    }

    #[test]
    fn rejects_unmapped_verifiable_build_and_untrusted_images() {
        for image in [
            String::new(),
            "4.1.0".into(),
            REPOSITORY.into(),
            format!("{REPOSITORY}:latest"),
            format!("{REPOSITORY}:999.0.0"),
            format!("{REPOSITORY}:4.1.1@{DIGEST}"),
            format!("{REPOSITORY}@sha256:{}", "a".repeat(64)),
            "ellipsislabs/solana:1.16.10".into(),
            "quay.io/ottersec/other:v1.2.2".into(),
            "quay.io/ottersec/anchor-extra:v1.2.2".into(),
            format!("attacker/build@{DIGEST}"),
            format!("evil.example/{REPOSITORY}:4.1.0"),
            "ghcr.io/fragmetric-labs/solana-anchor:v0.32.1".into(),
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
