# Program built on the computer that makes the image, for each architecture (nothing emulated).
FROM --platform=$BUILDPLATFORM rust:1-alpine AS build
ARG TARGETARCH
ARG TARGETVARIANT
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN set -eu; \
    case "$TARGETARCH$TARGETVARIANT" in \
        amd64*) target=x86_64-unknown-linux-musl ;; \
        arm64*) target=aarch64-unknown-linux-musl ;; \
        armv7) target=armv7-unknown-linux-musleabihf ;; \
        *) echo "unknown architecture: $TARGETARCH$TARGETVARIANT"; exit 1 ;; \
    esac; \
    rustup target add "$target"; \
    RUSTFLAGS="-C linker=rust-lld" cargo build --release --locked --target "$target"; \
    cp "target/$target/release/roselet-hook" /roselet-hook

# Official image with docker, compose, buildx, git and ssh. Docker 19.03 or later on the server.
FROM docker:29-cli
COPY --from=build /roselet-hook /usr/local/bin/roselet-hook
ENV ROSELET_HOOK_DIR=/opt/roselet-hook
EXPOSE 8480
HEALTHCHECK --interval=60s --timeout=5s CMD ["roselet-hook", "health"]
ENTRYPOINT ["roselet-hook"]
CMD ["serve"]
