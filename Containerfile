# Image with the `dolly` command, Python and Node.js. Everything in it runs as an
# unprivileged user. Instances belong in a volume mounted at /data.
#
#   podman build -t dolly .        (or: docker build -f Containerfile -t dolly .)
FROM docker.io/library/rust:1-slim-trixie AS build
WORKDIR /source
COPY . .
RUN cargo build --release --locked -p dolly-cli

FROM docker.io/library/debian:trixie-slim
RUN apt-get update \
    && apt-get install --yes --no-install-recommends python3 nodejs \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -o 65532 -g 65532 /data
COPY --from=build /source/target/release/dolly /usr/local/bin/dolly
USER 65532:65532
# A container may not create the namespaces that confine single modules. It is the
# boundary itself, for all modules together. See docs/confinement.md.
ENV DOLLY_HOME=/data/home DOLLY_UNCONFINED=1
WORKDIR /data
VOLUME /data
ENTRYPOINT ["dolly"]
