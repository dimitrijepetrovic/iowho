# iowho build pipeline

`Jenkinsfile` at the repo root runs as one job, `iowho-build`. A Gogs push
webhook triggers it for `*/master`. It lints and tests the code, builds a `.deb`
for **Ubuntu 26.04 (resolute), amd64**, and publishes it to the Nexus apt
repository. The pipeline is adapted from `rust/rusty-sync`, minus its PR-checks
job. To add PR checks, copy that repo's `isPRBuild()` gate, its second job and
its second cache claim.

## Stages

| Stage | Gate |
|---|---|
| Checkout | records the branch and commit (this is a plain Pipeline job, so `when { branch }` does not work) |
| Bootstrap | apt cache config, build tools, adelie's CA, rustup with the toolchain pinned in `rust-toolchain.toml`, `git safe.directory` |
| Lint | `cargo fmt --check`, then `cargo clippy --release --locked --all-targets -- -D warnings` |
| Test | `cargo test --release --locked` |
| Package | `ci/build-deb.sh`, which runs `lintian --fail-on error`, then archives the `.deb` |
| Publish | only when the branch is `master` and the run is not UNSTABLE. Uploads `build/*.deb` to Nexus `apt-hosted`; any response other than HTTP 2xx fails the build |

The unit tests need no privileges. Anything that needs root (taskstats for
other tasks, the perf tracepoints) is not exercised in CI.

### The package

`ci/build-deb.sh` builds a binary package with `dpkg-deb` rather than a Debian
source package, because `dh-cargo` expects every crate to come from Debian.
The package contains:

- `/usr/sbin/iowho`: built with `--locked` against `Cargo.lock`, then stripped.
  It goes in `sbin` because it needs root, which is also where iotop installs.
- `/usr/share/doc/iowho/`: `README.md.gz`, `copyright` and `changelog.gz`.
- `Depends`, computed by `dpkg-shlibdeps` from the libraries the binary links
  (glibc and libgcc).

The version is a snapshot of the commit plus the Jenkins build number, for
example:

```
0.1.0+git20261219120000.1a2b3c4.b3      <Cargo.toml version>+git<commit time UTC>.<short sha>.b<BUILD_NUMBER>
```

The build number is there because Nexus refuses to replace a published version.
With it, rebuilding the same commit publishes a newer version. Outside Jenkins,
where `BUILD_NUMBER` is unset, the `.b<N>` part is left out. To cut a release,
bump `version` in `Cargo.toml`. For a one-off local build,
`VERSION=… ci/build-deb.sh` overrides the whole version string.

## The agent

The pod is declared inline as a single `ubuntu:26.04` container, so the binary
links against the same glibc as the release the package targets. These parts
are the same as in the other pipelines:

- node affinity to `k8s-dell-01` and `k8s-acer-01`;
- the `nexus-adelie-ca` ConfigMap, mounted at `/usr/local/share/ca-certificates`.

The build cache lives on the `iowho-build-cache` claim
(`jenkins/pipeline/cache-pvc.yaml`, 10 GiB on Longhorn), mounted at `/cache`.
It holds:

- `RUSTUP_HOME` and `CARGO_HOME`;
- `CARGO_TARGET_DIR`;
- apt's downloaded packages.

Bootstrap runs `cargo clean` once the target directory passes 6 GiB.
`disableConcurrentBuilds()` keeps the RWO claim to one pod at a time.

## Setup

`$JUSER` and `$TOKEN` are a Jenkins user and an API token. The admin token is
in Akeyless at `/misc/jenkins/api-token`, stored as JSON with `username` and
`password` fields (the token).

1. **The build cache:** `kubectl apply -f jenkins/pipeline/cache-pvc.yaml`
2. **The job:**
   ```bash
   curl -u "$JUSER:$TOKEN" -H 'Content-Type: application/xml' \
     --data-binary @jenkins/pipeline/job-iowho-build.xml \
     'https://jenkins.jenkins.svc.home.k8s/createItem?name=iowho-build'
   ```
   To update the job, POST the same file to `.../job/iowho-build/config.xml`.
3. **Gogs deploy key (Gogs UI):** add the public key of the `gogs-deploy-key`
   Jenkins credential to `rust/iowho` under Settings → Deploy Keys. Read-only
   access is enough.
4. **Push webhook (Gogs UI):** go to Settings → Webhooks → Add Webhook → Gogs
   and set:
   - Payload URL: `https://jenkins.jenkins.svc.home.k8s/gogs-webhook/?job=iowho-build`
   - Content type: `application/json`
   - Secret: empty
   - Trigger: just the push event
5. **Nexus:** Publish uses the existing `nexus-apt` credential.

## Using the published package

To install from the repository, see "Using the published package" in rusty-sync's
`jenkins/pipeline/README.md`. Then:

```bash
sudo apt update && sudo apt install iowho
```
