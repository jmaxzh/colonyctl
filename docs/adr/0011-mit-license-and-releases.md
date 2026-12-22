# 0011. MIT license; publish only real releases

- Status: Accepted
- Date: 2026-12-21

## Decision
- colonyctl is MIT-licensed. Vendored or forked code keeps its original license and is listed in `THIRD-PARTY-NOTICES`.
- Packages are published to crates.io and npm only when they provide genuine functionality. Both registries prohibit
  publishing packages merely to reserve a name (crates.io usage policy; npm open-source terms), so we do not publish
  placeholders. All crates have `publish = false` until their first real release.
- The repository is a public repository under the maintainer's personal GitHub account. No organisation for now; if the
  project later moves to one, GitHub redirects the old URLs.
