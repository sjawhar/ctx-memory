# syntax=docker/dockerfile@sha256:a57df69d0ea827fb7266491f2813635de6f17269be881f696fbfdf2d83dda33e
# The Dockerfile frontend above is docker/dockerfile:1.7 (1.7.1), pinned by the digest of its
# multi-platform index, as probes/replay/Dockerfile pins it.
#
# The eval's image: the image under test (BASE, an ingest image that meets docs/deployment.md's
# "The ingest cycle", such as ghcr.io/sjawhar/ctx-memory/agent or a deployment's own), with what
# one eval run needs beside its runner: a model provider file for an image that names none of its
# own, and run-case.sh. Its runner, ctx, git, omp, skills and policy are the image's, untouched.
# scripts/eval builds it; by hand, from the repository root:
#   docker build --build-arg BASE=<image> -t ctx-eval evals
ARG BASE
FROM ${BASE}
USER root
# git is the image's own: ctx needs it to serve its tree, so an ingest image carries it
# (images/agent/Dockerfile installs it), and the eval installs nothing the base image's digest
# does not fix. A base without git is no ingest image, and its build fails here.
# The provider file names one provider at the placeholder address run-cycle.sh replaces with
# CTX_MODEL_BASE_URL, and the key file it writes (runner/models.example.yml); run-case.sh names it
# only when the image names no provider file of its own.
RUN set -eu; \
    command -v git >/dev/null 2>&1 || { \
        echo 'the image under test has no git, which ctx needs to serve its tree; the eval installs none' >&2; \
        exit 1; \
    }; \
    install -d -m 0755 /etc/ctx-memory; \
    printf '%s\n' 'providers:' '  anthropic:' '    baseUrl: "@CTX_MODEL_BASE_URL@"' \
        '    apiKey: "!cat /run/ctx-agent/model-key"' > /etc/ctx-memory/eval-models.yml; \
    chmod 0644 /etc/ctx-memory/eval-models.yml
COPY --chown=0:0 --chmod=0755 run-case.sh /usr/local/bin/ctx-eval-run-case
ENTRYPOINT []
