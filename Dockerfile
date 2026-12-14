# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p mail2files

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 --home-dir /var/lib/mail2files \
        --shell /usr/sbin/nologin mail2files \
    && mkdir -p /etc/mail2files /var/lib/mail2files /srv/mail2files/trail \
    && chown -R mail2files:mail2files /var/lib/mail2files /srv/mail2files
COPY --from=build /src/target/release/mail2files /usr/local/bin/mail2files
COPY examples/mail2files.toml /etc/mail2files/mail2files.toml.example
USER mail2files
ENV MAIL2FILES_STATE_DIR=/var/lib/mail2files
EXPOSE 2525
VOLUME ["/var/lib/mail2files", "/srv/mail2files"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
    CMD bash -c 'exec 3<>/dev/tcp/127.0.0.1/2525 && head -c 3 <&3 | grep -q 220'
ENTRYPOINT ["/usr/local/bin/mail2files"]
CMD ["--config", "/etc/mail2files/mail2files.toml"]
