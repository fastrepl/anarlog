FROM caddy:2.11.1-alpine

RUN setcap -r /usr/bin/caddy

COPY otel/caddy/Caddyfile /etc/caddy/Caddyfile
