// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The source offer (`NFR-7`, amendment 0045): where to get the exact source of the software that
//! answers.
//!
//! The core this service reaches runs a runtime and a kernel that are copyleft (the runtime under
//! the GNU AGPL, version 3 or later, and modified), so a user of the service over the network is
//! offered the corresponding source of what it runs (AGPL §13). The offer names four things, each
//! by an exact revision a person can check out: the core host image, this repository's ingress and
//! services, the runtime fork and the kernel with its patches.
//!
//! - The core is the part that runs the modified runtime, and its image is built and rolled
//!   separately from ingress, so its source commit can differ from ingress's. The deployment
//!   records it beside the image's pinned digest (`core_source` in `ingress.json`,
//!   [`CoreSource`]); absent, the offer says `commit: null` for the core and still names the
//!   repository.
//! - The aledgent revision is the one this binary was built from. The image build stamps it
//!   (`ALEDGENT_SOURCE_COMMIT`, `deploy/docker/services.Dockerfile`); a build that was not stamped
//!   says so with `commit: null` and still names the repository. It is read at compile time, so it
//!   cannot be changed by the environment the service runs in.
//! - The runtime and the kernel are pinned in `deploy/docker/core.Dockerfile` and
//!   `tools/cipherclerk-patched.sh`. A test reads both files and fails if these constants differ.
//!
//! The document names no host, address, key, credential or ledger fact, so it is public like the
//! API description. It is the same bytes for a build, so it is serialised once.

use serde_json::{Value, json};

/// The public repository this service is built from.
pub const ALEDGENT_REPOSITORY: &str = "https://github.com/bloque-app/aledgent";

/// The revision this binary was built from, when the build was stamped.
pub const ALEDGENT_COMMIT: Option<&str> = option_env!("ALEDGENT_SOURCE_COMMIT");

/// The runtime fork's public mirror.
pub const RUNTIME_REPOSITORY: &str = "https://github.com/bloque-app/vos";
/// The revision of the runtime the core is built from (`VOS_REV` in `core.Dockerfile`).
pub const RUNTIME_COMMIT: &str = "bd8d1bb70551391a4c80a96c2249313ab7e0a0fc";
/// The mirror's tag at that revision.
pub const RUNTIME_TAG: &str = "aledgent-pin/bd8d1bb";

/// The kernel's upstream repository.
pub const KERNEL_REPOSITORY: &str = "https://codeberg.org/Virto/CipherClerk";
/// The kernel's base revision (`REV` in `tools/cipherclerk-patched.sh`).
pub const KERNEL_COMMIT: &str = "e9a7b0851f183c14dbd1635dbf0437c86682ad6f";
/// The patches applied to it, in this repository at the aledgent revision above.
pub const KERNEL_PATCHES_DIR: &str = "proposals/cipherclerk";
/// The patch files applied, in order (`PATCHES` in `tools/cipherclerk-patched.sh`).
pub const KERNEL_PATCHES: [&str; 4] = [
    "0001-randomness-as-a-parameter.patch",
    "0003-vos-blake2b.patch",
    "0004-static-empty-chain.patch",
    "0005-current-precompile-shim.patch",
];

/// The path the offer is served at, and the one every response points to.
pub const PATH: &str = "/source";

/// The `Link` header every response carries: it names the offer and nothing else.
pub const LINK_HEADER: &str = "</source>; rel=\"source\"";

/// The core host image's source, as the deployment records it beside the image's pinned digest.
///
/// Optional in the deployment file; checked when the file is read, so a mistyped value stops the
/// start instead of being offered as the source.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields, try_from = "RawCoreSource")]
pub struct CoreSource {
    /// The full commit of [`ALEDGENT_REPOSITORY`] the core host image was built from: 40 hex digits.
    pub commit: String,
    /// The image's pinned digest, `sha256:` and 64 hex digits, when the deployment names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCoreSource {
    commit: String,
    #[serde(default)]
    image_digest: Option<String>,
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl TryFrom<RawCoreSource> for CoreSource {
    type Error = String;
    fn try_from(r: RawCoreSource) -> Result<Self, String> {
        if !is_hex(&r.commit, 40) {
            return Err("core_source.commit must be a full commit: 40 lowercase hex digits".into());
        }
        if let Some(d) = &r.image_digest
            && !d.strip_prefix("sha256:").is_some_and(|h| is_hex(h, 64))
        {
            return Err(
                "core_source.image_digest must be sha256: and 64 lowercase hex digits".into(),
            );
        }
        Ok(CoreSource {
            commit: r.commit,
            image_digest: r.image_digest,
        })
    }
}

/// The offer, with the aledgent revision given (so a test can stamp one) and no core source.
pub fn document_for(commit: Option<&str>) -> Value {
    document_with(commit, None)
}

/// The offer, with the aledgent revision and the core host image's source given.
pub fn document_with(commit: Option<&str>, core: Option<&CoreSource>) -> Value {
    // A revision in the tree and in the patch links; with none, the default branch.
    let reference = commit.filter(|c| !c.is_empty()).unwrap_or("main");
    let patches: Vec<Value> = KERNEL_PATCHES
        .iter()
        .map(|p| {
            json!({
                "file": p,
                "url": format!("{ALEDGENT_REPOSITORY}/blob/{reference}/{KERNEL_PATCHES_DIR}/{p}"),
            })
        })
        .collect();
    json!({
        "offer": "The corresponding source of the software that answers this service, offered \
                  under section 13 of the GNU Affero General Public License, version 3 or later. \
                  Each entry below names an exact revision.",
        "licence": "AGPL-3.0-or-later",
        // The core host image: the part that runs the modified runtime. Its own revision, which
        // can differ from the aledgent (ingress and services) revision below.
        "core": {
            "repository": ALEDGENT_REPOSITORY,
            "commit": core.map(|c| c.commit.as_str()),
            "image_digest": core.and_then(|c| c.image_digest.as_deref()),
            "url": format!(
                "{ALEDGENT_REPOSITORY}/tree/{}",
                core.map_or("main", |c| c.commit.as_str())
            ),
        },
        "aledgent": {
            "repository": ALEDGENT_REPOSITORY,
            "commit": commit.filter(|c| !c.is_empty()),
            "url": format!("{ALEDGENT_REPOSITORY}/tree/{reference}"),
        },
        "runtime": {
            "repository": RUNTIME_REPOSITORY,
            "commit": RUNTIME_COMMIT,
            "tag": RUNTIME_TAG,
            "url": format!("{RUNTIME_REPOSITORY}/tree/{RUNTIME_TAG}"),
        },
        "kernel": {
            "repository": KERNEL_REPOSITORY,
            "commit": KERNEL_COMMIT,
            "url": format!("{KERNEL_REPOSITORY}/src/commit/{KERNEL_COMMIT}"),
            "patches": patches,
        },
    })
}

/// The offer for this build, with the deployment's core source when it records one.
pub fn document(core: Option<&CoreSource>) -> Value {
    document_with(ALEDGENT_COMMIT, core)
}

/// The offer, serialised.
pub fn document_text(core: Option<&CoreSource>) -> String {
    serde_json::to_string(&document(core)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

    fn read(path: &str) -> String {
        std::fs::read_to_string(format!("{ROOT}/{path}")).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    /// The value of `NAME=value` or `ARG NAME=value` on its first line in a file.
    fn assignment(text: &str, name: &str) -> String {
        text.lines()
            .find_map(|l| {
                l.trim_start_matches("ARG ")
                    .strip_prefix(&format!("{name}="))
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| panic!("no {name}"))
    }

    /// `NFR-7`, amendment 0045: the revisions the offer names are the ones the build uses.
    #[test]
    fn nfr_7_the_offer_names_the_revisions_the_build_pins() {
        let core = read("deploy/docker/core.Dockerfile");
        let revs: Vec<_> = core
            .lines()
            .filter_map(|l| l.strip_prefix("ARG VOS_REV="))
            .collect();
        assert!(!revs.is_empty());
        assert!(revs.iter().all(|r| *r == RUNTIME_COMMIT), "{revs:?}");
        assert_eq!(
            &RUNTIME_COMMIT[..7],
            RUNTIME_TAG.trim_start_matches("aledgent-pin/")
        );

        let script = read("tools/cipherclerk-patched.sh");
        assert_eq!(assignment(&script, "REV"), KERNEL_COMMIT);
        // The patches the script applies: 0001 and 0003-0005, all of which exist.
        for p in KERNEL_PATCHES {
            assert!(
                std::path::Path::new(&format!("{ROOT}/{KERNEL_PATCHES_DIR}/{p}")).is_file(),
                "{p}"
            );
        }
        assert!(script.contains("0001*.patch") && script.contains("000[3-5]*.patch"));
        let on_disk = std::fs::read_dir(format!("{ROOT}/{KERNEL_PATCHES_DIR}"))
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| {
                n.ends_with(".patch")
                    && (n.starts_with("0001") || n[..4] >= *"0003" && n[..4] <= *"0005")
            })
            .count();
        assert_eq!(on_disk, KERNEL_PATCHES.len());
    }

    /// The core source is read from the deployment file and checked: a short commit, uppercase hex or
    /// a malformed digest stops the start; the digest is optional; unknown keys are refused.
    #[test]
    fn nfr_7_core_source_is_checked_when_the_file_is_read() {
        let sha = "e1d3f7cf639da525fb8266f5131700bcf2c6e87b";
        let ok: CoreSource = serde_json::from_value(json!({ "commit": sha })).unwrap();
        assert_eq!(ok.image_digest, None);
        let digest = format!("sha256:{}", "0".repeat(64));
        let ok: CoreSource =
            serde_json::from_value(json!({ "commit": sha, "image_digest": digest })).unwrap();
        assert_eq!(ok.image_digest.as_deref(), Some(digest.as_str()));
        for bad in [
            json!({ "commit": "e1d3f7c" }),
            json!({ "commit": sha.to_uppercase() }),
            json!({ "commit": sha, "image_digest": "sha256:abc" }),
            json!({ "commit": sha, "image_digest": "0".repeat(64) }),
            json!({ "commit": sha, "extra": 1 }),
            json!({}),
        ] {
            assert!(
                serde_json::from_value::<CoreSource>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    /// Core present: its commit and digest, each with a URL; absent: `commit: null`, still the repository.
    #[test]
    fn nfr_7_the_core_component_is_present_or_null() {
        let sha = "e1d3f7cf639da525fb8266f5131700bcf2c6e87b";
        let core = CoreSource {
            commit: sha.into(),
            image_digest: None,
        };
        let v = document_with(
            Some("0123456789abcdef0123456789abcdef01234567"),
            Some(&core),
        );
        assert_eq!(v["core"]["commit"], sha);
        assert_eq!(v["core"]["image_digest"], Value::Null);
        assert_ne!(v["core"]["commit"], v["aledgent"]["commit"]);
        let v = document_with(None, None);
        assert_eq!(v["core"]["commit"], Value::Null);
        assert_eq!(v["core"]["repository"], ALEDGENT_REPOSITORY);
        assert_eq!(v["core"]["url"], format!("{ALEDGENT_REPOSITORY}/tree/main"));
    }

    #[test]
    fn nfr_7_the_offer_carries_no_deployment_data() {
        let text = document_text(None);
        for forbidden in [
            "pandres95",
            "localhost",
            "127.0.0.1",
            "token",
            "secret",
            "@",
        ] {
            assert!(!text.contains(forbidden), "{forbidden}");
        }
    }
}
