# syntax=docker/dockerfile@sha256:a57df69d0ea827fb7266491f2813635de6f17269be881f696fbfdf2d83dda33e
# The Dockerfile frontend above is docker/dockerfile:1.7 (1.7.1), pinned by the digest of its
# multi-platform index (`docker buildx imagetools inspect docker/dockerfile:1.7`, 2026-12-15),
# because a tag can be moved to another image.
ARG BASE
ARG RUNNER_STAGE=released-runner
FROM ${BASE} AS released-runner
USER root
RUN apt-get update \
    && apt-get install -y --no-install-recommends git \
    && rm -rf /var/lib/apt/lists/* \
    && printf '%s\n' 'providers:' '  anthropic:' '    baseUrl: "@CTX_MODEL_BASE_URL@"' \
       '    apiKey: "!cat /run/ctx-agent/model-key"' > /etc/ctx-memory/replay-models.yml \
    && chmod 0644 /etc/ctx-memory/replay-models.yml
ENV CTX_MODELS_FILE=/etc/ctx-memory/replay-models.yml
# The trial reads what each session read with lib/reads.jq and reports it with lib/trial-reads.sh,
# which it sources, so the three travel together.
COPY --from=trial --chown=0:0 --chmod=0755 /thread-trial.sh /usr/local/bin/
COPY --from=trial --chown=0:0 --chmod=0644 /lib/reads.jq /lib/trial-reads.sh /usr/local/bin/lib/
# The trial reads the checkout's contract.jq, sessions.sh and trial-reviews.sh from a library of
# its own, so a released runner's older /usr/local/bin/lib, which that runner keeps reading, does
# not decide how the trial reads its reports.
COPY --from=trial --chown=0:0 --chmod=0644 /lib/contract.jq /lib/sessions.sh /lib/trial-reviews.sh /usr/local/lib/ctx-trial/
RUN rm -rf /opt/ctx-memory/skills
COPY --from=skills --chown=0:0 / /opt/ctx-memory/skills/
RUN find /opt/ctx-memory/skills -type d -exec chmod 0755 {} + \
    && find /opt/ctx-memory/skills -type f -exec chmod 0644 {} +
ENTRYPOINT []

FROM released-runner AS with-runner
RUN rm -rf /usr/local/bin/lib
COPY --from=runner --chown=0:0 --chmod=0755 /run-cycle.sh /thread-report.sh /usr/local/bin/
COPY --from=runner --chown=0:0 /lib/ /usr/local/bin/lib/
# The trial's reads.jq and trial-reads.sh travel with thread-trial.sh, and the given runner's
# library may lack them.
COPY --from=trial --chown=0:0 --chmod=0644 /lib/reads.jq /lib/trial-reads.sh /usr/local/bin/lib/
# run-cycle.sh reads the session's policy and tools from CTX_RUNNER_ROOT, /opt/ctx-memory here,
# and refuses them unless they are root's and closed to others.
COPY --from=runner --chown=0:0 --chmod=0644 /policy.yml /ctx-record.ts /opt/ctx-memory/
RUN find /usr/local/bin/lib -type d -exec chmod 0755 {} + \
    && find /usr/local/bin/lib -type f -exec chmod 0644 {} +

FROM ${RUNNER_STAGE} AS with-ctx
COPY --from=ctx --chown=0:0 --chmod=0755 /ctx /usr/local/bin/ctx
