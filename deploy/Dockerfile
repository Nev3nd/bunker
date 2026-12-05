FROM rust:1.100.1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
RUN cargo build --locked --release -p bunker-server

FROM debian:bookworm-slim
COPY --from=build /src/target/release/bunker-server /usr/local/bin/bunker-server
USER 65532:65532
EXPOSE 7443/tcp
ENTRYPOINT ["/usr/local/bin/bunker-server", "/config/server.toml"]
