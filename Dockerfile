# Builds the daemon from this repository: docker build --build-arg VERSION=3.0.0 .
FROM debian:13-slim AS build
ARG VERSION
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl git xz-utils build-essential pkg-config && useradd --create-home build && install -d -o build /out /tools
COPY --chown=build . /src
USER build
RUN AIRLINK_TOOLS=/tools bash /src/deploy/build.sh "$VERSION" /out/daemon

FROM debian:13-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates nftables git && apt-get clean
COPY --from=build /out/daemon/ /opt/airlink/
COPY deploy/entrypoint.sh /usr/local/bin/entrypoint
ENTRYPOINT ["entrypoint"]
