# 441khz: one binary plus the tools it shells out to (ffmpeg for thumbnails and split
# tracks, fpcalc for later, curl for the health check).
FROM docker.io/library/rust:1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY web ./web
# The release tag (on a tag push) and commit, shown by `khz --version`, /healthz and the
# web UI. CI sets them; without VERSION, Cargo.toml's version is used.
ARG GIT_SHA=
ARG VERSION=
RUN KHZ_GIT_SHA="$GIT_SHA" KHZ_VERSION="$VERSION" cargo build --release --locked

FROM docker.io/library/debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates ffmpeg libchromaprint-tools curl \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/khz /usr/local/bin/khz
LABEL org.opencontainers.image.title="441khz" \
      org.opencontainers.image.description="A self-hosted, CD-centric music library and streaming server" \
      org.opencontainers.image.source="https://github.com/svirpridon/441khz"
ENV KHZ_SOURCE=/music KHZ_LIBRARY=/music/library KHZ_DATA=/data KHZ_LISTEN=0.0.0.0:4410
VOLUME ["/data"]
EXPOSE 4410
ENTRYPOINT ["khz"]
CMD ["serve"]
