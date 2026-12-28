# 441khz: one binary plus the tools it shells out to (ffmpeg for thumbnails and split
# tracks, fpcalc for later, curl for the health check).
FROM docker.io/library/rust:1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY web ./web
RUN cargo build --release --locked

FROM docker.io/library/debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates ffmpeg libchromaprint-tools curl \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/khz /usr/local/bin/khz
ENV KHZ_SOURCE=/music KHZ_LIBRARY=/music/library KHZ_DATA=/data KHZ_LISTEN=0.0.0.0:4410
VOLUME ["/data"]
EXPOSE 4410
ENTRYPOINT ["khz"]
CMD ["serve"]
