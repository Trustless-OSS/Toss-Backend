FROM rust:bookworm AS build
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends cmake && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock Toasty.toml ./
COPY toasty ./toasty
COPY src ./src
RUN cargo build --locked --release --bin toss-backend

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libssl3 && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=build /app/target/release/toss-backend /usr/local/bin/toss-backend
ENV NODE_ENV=production PORT=5000 LOG_LEVEL=info
EXPOSE 5000
USER 65534:65534
CMD ["toss-backend"]
