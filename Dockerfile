FROM rust:1-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends gcc make && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY . .

RUN cargo build --release --locked && \
    ./target/release/pith compile compiler/ir_driver.pith compiler/ir_driver && \
    ./target/release/pith compile compiler/pith_main.pith compiler/pith_main && \
    ./target/release/pith compile backend/llvm/pith/llvm_driver.pith backend/llvm/pith/llvm_driver && \
    ./target/release/pith compile backend/shared/pith/count_checker.pith backend/shared/pith/count_checker

# ---

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates gcc libc6-dev && \
    rm -rf /var/lib/apt/lists/* && \
    groupadd -g 1000 pith && \
    useradd -m -u 1000 -g pith pith

COPY --from=builder /src/target/release/pith /usr/local/bin/pith
COPY --from=builder /src/target/release/libpith_runtime.a /usr/local/lib/pith/libpith_runtime.a
COPY --from=builder /src/compiler/pith_main /opt/pith/compiler/pith_main
COPY --from=builder /src/compiler/ir_driver /opt/pith/compiler/ir_driver
COPY --from=builder /src/backend/llvm/pith/llvm_driver /src/backend/shared/pith/count_checker /opt/pith/lib/
COPY --from=builder /src/std /opt/pith/std
COPY --from=builder /src/docs /opt/pith/docs

ENV PITH_HOME=/opt/pith
ENV PITH_RUNTIME_LIB=/usr/local/lib/pith/libpith_runtime.a
ENV PITH_SELF_HOST=/opt/pith/compiler/pith_main
ENV PITH_IR_DRIVER=/opt/pith/compiler/ir_driver

USER pith
ENTRYPOINT ["pith"]
