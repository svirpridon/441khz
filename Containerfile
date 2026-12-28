# 441khz: one binary plus the tools it shells out to.
FROM docker.io/library/rust:1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY web ./web
RUN cargo build --release --locked

FROM docker.io/library/debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates ffmpeg libchromaprint-tools \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/khz /usr/local/bin/khz
ENV KHZ_SOURCE=/music KHZ_LIBRARY=/music/library KHZ_DATA=/data
VOLUME ["/data"]
ENTRYPOINT ["khz"]
CMD ["status"]
