# The test Postgres that scripts/test-pg starts: PostgreSQL 17 with the two extensions the Postgres
# store needs, pgvector and pg_textsearch, at the versions Cloud SQL for PostgreSQL 17 offers, and
# TLS from a certificate authority of its own, so a client's check of the server's certificate has
# something to pass and to fail. It is for tests alone: its passwords and keys are not secrets.
#
# Each download is pinned by its SHA-256, for amd64 and arm64 machines alike: the build fetches
# both and installs the one of its own architecture. pgvector is 0.8.5, the version Cloud SQL's
# extensions page names for PostgreSQL 17; PGDG's bookworm suite has moved past it, so its .deb
# comes from PGDG's archive. pg_textsearch is 1.6.1, the newest 1.x release, whose release ships
# its .deb inside a zip; Cloud SQL's pages name no pg_textsearch version, so this moves to the one
# a Cloud SQL instance lists in pg_available_extensions once one is read.
FROM postgres:17-bookworm@sha256:d37cf83f425854e3332fe14def56d7f1562ee512fe7b7888b9754e3b62d32a85

ADD --checksum=sha256:2636aa268c874513625e79195f1cb8ecfdb03b51e95211122256d72c8a010d1a \
    https://apt-archive.postgresql.org/pub/repos/apt/pool/main/p/pgvector/postgresql-17-pgvector_0.8.5-1.pgdg12%2B1_amd64.deb \
    /tmp/amd64/pgvector.deb
ADD --checksum=sha256:deff77ef2a13f1db6417c353ed23c96f8f816012f22af4b469a0f290ecf0c51d \
    https://apt-archive.postgresql.org/pub/repos/apt/pool/main/p/pgvector/postgresql-17-pgvector_0.8.5-1.pgdg12%2B1_arm64.deb \
    /tmp/arm64/pgvector.deb
ADD --checksum=sha256:d94b3efa913381ef62f6ac49ee7d89d672794275a94e817cf0d1bc8bb30c33e0 \
    https://github.com/timescale/pg_textsearch/releases/download/v1.6.1/pg-textsearch-v1.6.1-pg17-amd64.zip \
    /tmp/amd64/pg_textsearch.zip
ADD --checksum=sha256:8669cb8ef590664dea17b9628f248fa4115093b3c8b784a0fd2c032c492021df \
    https://github.com/timescale/pg_textsearch/releases/download/v1.6.1/pg-textsearch-v1.6.1-pg17-arm64.zip \
    /tmp/arm64/pg_textsearch.zip

RUN set -eux; \
    architecture="$(dpkg --print-architecture)"; \
    case "$architecture" in \
        amd64) textsearch=ce378aaf21da1e0ce1b72605f08439e9a23cf162e7d1b3f66c4c3ea3db8fa28a ;; \
        arm64) textsearch=11101170633c57fc4635991396913bd67417509f7bbe7167351ef3e487d64b87 ;; \
        *) echo "no pinned pgvector or pg_textsearch for $architecture" >&2; exit 1 ;; \
    esac; \
    deb="pg-textsearch-postgresql-17_1.6.1-1_$architecture.deb"; \
    apt-get update; \
    apt-get install -y --no-install-recommends unzip; \
    unzip -d /tmp "/tmp/$architecture/pg_textsearch.zip" "$deb"; \
    echo "$textsearch  /tmp/$deb" | sha256sum --check --strict; \
    dpkg -i "/tmp/$architecture/pgvector.deb" "/tmp/$deb"; \
    apt-get purge -y --auto-remove unzip; \
    rm -rf /var/lib/apt/lists/* /tmp/amd64 /tmp/arm64 "/tmp/$deb"

# A certificate authority and a server certificate it signs. The certificate names a host no
# client uses, so a client that checked the name, which the store's verify-ca check does not,
# would fail. The authority's key is thrown away once it has signed.
RUN set -eux; \
    mkdir /etc/ctx-test-tls; \
    cd /etc/ctx-test-tls; \
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 3650 \
        -subj '/CN=ctx test certificate authority' \
        -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign,cRLSign \
        -keyout ca.key -out ca.pem; \
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
        -subj '/CN=ctx-test-postgres.invalid' -keyout server.key -out server.csr; \
    printf '%s\n' 'basicConstraints=critical,CA:FALSE' 'keyUsage=critical,digitalSignature' \
        'extendedKeyUsage=serverAuth' 'subjectAltName=DNS:ctx-test-postgres.invalid' > server.ext; \
    openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 3650 \
        -extfile server.ext -out server.pem; \
    rm ca.key ca.srl server.csr server.ext; \
    chown postgres:postgres server.key; \
    chmod 600 server.key

CMD ["postgres", \
     "-c", "shared_preload_libraries=pg_textsearch", \
     "-c", "ssl=on", \
     "-c", "ssl_cert_file=/etc/ctx-test-tls/server.pem", \
     "-c", "ssl_key_file=/etc/ctx-test-tls/server.key"]
