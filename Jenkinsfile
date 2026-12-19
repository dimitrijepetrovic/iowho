// Jenkins pipeline for iowho.
//
// One job, `iowho-build`, tracks */master through a Gogs push webhook: lint,
// test, build the .deb for Ubuntu 26.04 and publish it to the Nexus apt
// repository. Adapted from rusty-sync's pipeline, without its PR-checks job.
// See jenkins/pipeline/README.md.

pipeline {
    // This Jenkins has no static executors, so the pod is declared inline.
    // Plain ubuntu:26.04 (resolute) so the binary links against exactly the
    // glibc of the release the package targets; Bootstrap installs the
    // toolchain pinned in rust-toolchain.toml.
    agent {
        kubernetes {
            defaultContainer 'build'
            yaml '''
apiVersion: v1
kind: Pod
spec:
  # Same two nodes the Jenkins chart and every other pipeline here use.
  affinity:
    nodeAffinity:
      requiredDuringSchedulingIgnoredDuringExecution:
        nodeSelectorTerms:
          - matchExpressions:
              - key: kubernetes.io/hostname
                operator: In
                values:
                  - k8s-dell-01
                  - k8s-acer-01
  containers:
    - name: build
      image: ubuntu:26.04
      command: ['cat']
      tty: true
      volumeMounts:
        # Toolchain, crates registry, target dir and apt downloads; survives
        # the pod. See jenkins/pipeline/cache-pvc.yaml.
        - name: cache
          mountPath: /cache
        # adelie's self-signed CA, for the Nexus upload. Bootstrap runs
        # update-ca-certificates to pick it up.
        - name: nexus-ca
          mountPath: /usr/local/share/ca-certificates
          readOnly: true
      resources:
        # A release build of ~100 crates with LTO.
        requests:
          cpu: '2'
          memory: 2Gi
        limits:
          memory: 4Gi
  volumes:
    - name: cache
      persistentVolumeClaim:
        claimName: iowho-build-cache
    - name: nexus-ca
      configMap:
        name: nexus-adelie-ca
'''
        }
    }

    options {
        timestamps()
        ansiColor('xterm')
        timeout(time: 45, unit: 'MINUTES')
        buildDiscarder(logRotator(numToKeepStr: '30'))
        disableConcurrentBuilds()
    }

    environment {
        NEXUS_APT_URL = 'https://adelie.home.p:8443/repository/apt-hosted'
        // The dedicated apt publishing login (write access to apt-hosted).
        NEXUS_CREDENTIALS_ID = 'nexus-apt'

        DEBIAN_FRONTEND = 'noninteractive'
        CARGO_TERM_COLOR = 'always'
        // All on the cache volume. disableConcurrentBuilds() above is what
        // makes that safe: one pod per job (and so per cache) at a time.
        CARGO_HOME = '/cache/cargo'
        RUSTUP_HOME = '/cache/rustup'
        CARGO_TARGET_DIR = '/cache/target'
    }

    stages {
        stage('Checkout') {
            steps {
                script {
                    // `when { branch 'master' }` reads BRANCH_NAME, which only a
                    // multibranch job sets. These are plain Pipeline jobs, so
                    // the branch is read from what checkout resolved instead.
                    def scmVars = checkout scm
                    env.GIT_COMMIT_SHA = scmVars.GIT_COMMIT
                    env.GIT_BRANCH_NAME = (scmVars.GIT_BRANCH ?: '').replaceFirst(/^origin\//, '')
                    echo "branch=${env.GIT_BRANCH_NAME} commit=${env.GIT_COMMIT_SHA}"
                }
            }
        }

        stage('Bootstrap') {
            steps {
                sh '''
                    set -eu
                    # Keep downloaded .debs on the cache volume. The image's
                    # docker-clean hook would delete them after every install.
                    rm -f /etc/apt/apt.conf.d/docker-clean
                    mkdir -p /cache/apt/partial
                    echo 'Dir::Cache::Archives "/cache/apt";' > /etc/apt/apt.conf.d/99cache

                    # Error-Mode=any: by default `apt-get update` exits 0 even when
                    # every fetch failed, which would skip this retry.
                    for i in $(seq 1 15); do
                        apt-get update -qq -o APT::Update::Error-Mode=any && break
                        [ "$i" = 15 ] && { echo "no egress after 15 attempts (apt-get update)" >&2; exit 1; }
                        sleep 2
                    done
                    echo "egress: ok"

                    apt-get install -y -qq --no-install-recommends \\
                        build-essential ca-certificates curl dpkg-dev git lintian
                    update-ca-certificates

                    # The toolchain version (and clippy/rustfmt) comes from
                    # rust-toolchain.toml; rustup installs it on first use.
                    # Installed once onto the cache volume; later builds reuse it.
                    if [ ! -x "$CARGO_HOME/bin/rustup" ]; then
                        curl -sSf --retry 5 https://sh.rustup.rs | sh -s -- -y -q --no-modify-path --profile minimal --default-toolchain none
                    fi
                    # Not via PATH in `environment`: the kubernetes plugin would
                    # take it from the agent, not this container. rustup's
                    # proxies dispatch on their own name, so symlinks work.
                    ln -sf "$CARGO_HOME"/bin/* /usr/local/bin/
                    rustup toolchain install
                    rustc --version
                    cargo --version

                    # The target dir only grows (old dependency versions,
                    # previous toolchains). Start it over past 6 GiB of the
                    # volume's 10.
                    used=$(du -sm "$CARGO_TARGET_DIR" 2>/dev/null | cut -f1)
                    echo "cache: target ${used:-0} MiB, registry $(du -sm "$CARGO_HOME/registry" 2>/dev/null | cut -f1) MiB"
                    if [ "${used:-0}" -gt 6144 ]; then
                        echo "cache: target dir over 6 GiB, cleaning"
                        cargo clean
                    fi

                    # checkout ran over the agent's remoting channel (uid 1000);
                    # everything here runs as root. Same workspace, different
                    # user, so git refuses it without this.
                    git config --global --add safe.directory "$WORKSPACE"
                '''
            }
        }

        stage('Lint') {
            steps {
                sh '''
                    set -eu
                    cargo fmt --check
                    cargo clippy --release --locked --all-targets -- -D warnings
                '''
            }
        }

        stage('Test') {
            steps {
                // Release, like the shipped binary; it also shares Lint's build.
                sh 'cargo test --release --locked'
            }
        }

        stage('Package') {
            steps {
                // Snapshot version <Cargo.toml version>+git<commit time>.<sha>.b<build>,
                // lintian errors fail the build. See ci/build-deb.sh.
                sh './ci/build-deb.sh'
            }
            post {
                success {
                    archiveArtifacts artifacts: 'build/*.deb', fingerprint: true
                }
            }
        }

        stage('Publish') {
            when {
                allOf {
                    expression { env.GIT_BRANCH_NAME == 'master' }
                    expression { currentBuild.result == null }
                }
            }
            steps {
                withCredentials([usernamePassword(
                    credentialsId: NEXUS_CREDENTIALS_ID,
                    usernameVariable: 'NEXUS_USER',
                    passwordVariable: 'NEXUS_PASS'
                )]) {
                    // The credential goes to curl on stdin (-K -), not argv, and
                    // `set +x` stops sh echoing it. In curl's config syntax a
                    // quoted value treats \\ and " specially, so both are
                    // escaped. Nexus answers 201 to an apt upload; anything
                    // else is a failure.
                    sh '''
                        set +x
                        set -eu
                        cfg() { printf '%s' "$1" | sed 's/[\\\\"]/\\\\&/g'; }
                        for deb in build/*.deb; do
                            [ -e "$deb" ] || { echo "Package produced no .deb" >&2; exit 1; }
                            # Nexus refuses to overwrite a published version
                            # (HTTP 400 "cannot be updated"). The version carries
                            # BUILD_NUMBER, so this only matches if the job was
                            # recreated and its counter restarted.
                            name=$(dpkg-deb -f "$deb" Package)
                            pool="$NEXUS_APT_URL/pool/$(printf %.1s "$name")/$name/$(basename "$deb")"
                            if [ "$(curl -s -o /dev/null -w '%{http_code}' -I "$pool")" = 200 ]; then
                                echo "already published: $pool"
                                continue
                            fi
                            echo "publishing $deb to $NEXUS_APT_URL"
                            code=$(printf 'user = "%s:%s"\\n' "$(cfg "$NEXUS_USER")" "$(cfg "$NEXUS_PASS")" | \\
                                curl -sS -K - -o nexus-response.txt -w '%{http_code}' \\
                                    -H 'Content-Type: multipart/form-data' \\
                                    --data-binary "@$deb" "$NEXUS_APT_URL/")
                            echo "nexus: HTTP $code"
                            case "$code" in
                                2??) ;;
                                *) cat nexus-response.txt >&2; exit 1 ;;
                            esac
                        done
                    '''
                }
            }
        }
    }
}
