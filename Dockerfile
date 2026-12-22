# syntax=docker/dockerfile:1
# PhonaRelay server image. The client is not containerised; it needs direct access to the hardware.
#
#   docker build -t phonarelay-server .
#   cp config/server.example.toml config/server.toml   # then edit it
#   docker run -d -p 8444:8444 -v ./config:/etc/phonarelay:ro -v phonarelay-data:/var/lib/phonarelay phonarelay-server

FROM rust:1.100-slim-trixie AS build
# CMake, make and the C++ compiler build the bundled libopus, LAME and AWS-LC.
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake g++ make \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# Cargo needs every workspace member's manifest, so the whole workspace is copied
# (see .dockerignore); only the server is built.
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p phonarelay-server \
    && cp target/release/phonarelay-server /usr/local/bin/

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 phonarelay \
    && useradd --system --uid 10001 --gid phonarelay --home-dir /var/lib/phonarelay --shell /usr/sbin/nologin phonarelay \
    && install -d -o phonarelay -g phonarelay -m 750 /var/lib/phonarelay /etc/phonarelay
COPY --from=build /usr/local/bin/phonarelay-server /usr/local/bin/phonarelay-server

ENV PHONARELAY_CONFIG=/etc/phonarelay/server.toml
USER phonarelay
VOLUME ["/var/lib/phonarelay"]
EXPOSE 8444
ENTRYPOINT ["phonarelay-server"]
CMD ["serve"]
