FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release --locked && rm -rf src
COPY src ./src
COPY templates ./templates
COPY static ./static
RUN touch src/main.rs && cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/commons /usr/local/bin/commons
# A new volume mounted here takes this ownership, so uid 1000 can write to it.
RUN mkdir -p /data/media && chown 1000:1000 /data/media
USER 1000
ENV MEDIA_DIR=/data/media LISTEN=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/commons"]
CMD ["serve"]
