# Releases and installation

Install the CLI through mise, GitHub release downloads, or Homebrew. See
[installation](hosting.md#installing-the-binary) for platform requirements and commands.

## Release pipeline

Keep `VERSION`, the root package, and `aggr-lib` versions aligned. Commit the release and tag it
`vX.Y.Z`. The [release workflow](../.github/workflows/release.yml) verifies versions, runs CI, and
builds six archives for Linux, macOS, and Windows on amd64 and arm64. GitHub Releases receives the
archives, licenses, third-party notices, and `SHA256SUMS`.

mise installs those archives through `github:aymericbeaumet/aggr`. For the first release in a major
channel, wait until all six archives and their checksums are public, then create the new workflow
tag (for example, `v3`) at the same commit as the version tag. Later binary releases leave that
workflow tag in place.

The release then runs the [Homebrew workflow](../.github/workflows/homebrew.yml). It generates a
formula for the prebuilt macOS and Linux archives, verifies their release checksums, and tests the
installed binary before updating `Formula/aggr.rb` in `aymericbeaumet/homebrew-tap`.

## Repository Actions secrets

GitHub release creation uses the workflow's own `GITHUB_TOKEN`. Set `HOMEBREW_TAP_TOKEN` to a token
with Contents read/write access to `aymericbeaumet/homebrew-tap`. The workflow passes it only to
the tap-update step.

## Retry Homebrew publication

Open **Actions → publish Homebrew → Run workflow** and enter a stable release tag with
`SHA256SUMS` and archives that contain `THIRD_PARTY_NOTICES`. The installed binary must support
`dev --no-watch`. An identical formula update is a no-op. The update rejects older versions
and stops if the tap changed concurrently.

## Local verification

Run `mise run release` to build the optimized CLI, `mise run verify-release` to check its commands,
and `mise run homebrew-test` to exercise formula generation and tap update logic without updating
the tap.
