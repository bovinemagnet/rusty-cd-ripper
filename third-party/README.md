# Supplemental upstream notices

The published versions listed in `upstream-notices.json` omit standalone notice
files from their `.crate` archives. These supplemental files were retrieved from
upstream repositories at the exact Git revisions in each crate's
`.cargo_vcs_info.json`. The manifest records the repository, revision, source URL,
upstream path, Git blob ID and SHA-256. Files are preserved byte-for-byte, including
their original line endings and final-newline behaviour.

The package builder checks the source archive against Cargo.lock and validates
the supplemental file's revision, repository and SHA-256 before bundling it.
Keep these entries version-specific when updating dependencies. A new dependency
version needs evidence from its own published VCS revision; do not silently reuse
an older notice or substitute generic licence text.

These are supporting documents, not licence overrides. They do not change Cargo
licence metadata or clear missing-notice review items. In particular, some upstream
notices link to licence terms rather than containing them. The generated package
inventory separately records source archives, notices and review items for the
crates actually compiled on that host.
