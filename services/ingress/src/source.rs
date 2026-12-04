// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The source offer (`NFR-7`, amendment 0045): where to get the exact source of the software that
//! answers.
//!
//! The core this service reaches runs a runtime and a kernel that are copyleft (the runtime under
//! the GNU AGPL, version 3 or later, and modified), so a user of the service over the network is
//! offered the corresponding source of what it runs (AGPL §13). The offer names three things, each
//! by an exact revision a person can check out: this repository, the runtime fork and the kernel
//! with its patches.
//!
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

/// The offer, with the aledgent revision given (so a test can stamp one).
pub fn document_for(commit: Option<&str>) -> Value {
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

/// The offer for this build.
pub fn document() -> Value {
    document_for(ALEDGENT_COMMIT)
}

/// The offer, serialised once.
pub fn document_text() -> &'static str {
    static TEXT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TEXT.get_or_init(|| serde_json::to_string(&document()).unwrap_or_default())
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

    #[test]
    fn nfr_7_the_offer_carries_no_deployment_data() {
        let text = document_text();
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
