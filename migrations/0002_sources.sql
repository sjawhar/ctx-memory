-- Source records: the messages the fetch stores and records cite, the windows that delivered
-- them, each source's declaration, and the vectors made of texts.

-- The vector type of the embedding cache. 0003_search.sql adds the search extensions.
CREATE EXTENSION IF NOT EXISTS vector;

-- A window counts for readers once its row is in.
CREATE TABLE fetch_window (
  id            text PRIMARY KEY,
  generated_at  timestamptz NOT NULL,
  indexed_at    timestamptz NOT NULL DEFAULT now()
);

-- Every version of every source record. seq keeps the order the records were stored in.
CREATE TABLE source_record (
  seq         bigint GENERATED ALWAYS AS IDENTITY UNIQUE,
  pointer     text NOT NULL,
  version     text NOT NULL,
  scheme      text NOT NULL,
  source      text NOT NULL,
  stream      text NOT NULL,
  thread      text,
  thread_key  text NOT NULL,
  ts          timestamptz NOT NULL,
  fetched_at  timestamptz NOT NULL,
  last_seen   timestamptz NOT NULL,
  json        jsonb NOT NULL,
  -- NULL for a record a live resolve obtained.
  window_id   text REFERENCES fetch_window,
  PRIMARY KEY (pointer, version)
);
CREATE INDEX source_record_thread ON source_record (thread);
CREATE INDEX source_record_thread_key ON source_record (thread_key, ts);
CREATE INDEX source_record_author ON source_record ((json ->> 'author_id'), ts);

-- Whether a source declares its records verbatim.
CREATE TABLE source_declaration (
  source    text PRIMARY KEY,
  verbatim  boolean NOT NULL
);

-- The vector of each text, by the text's hash and the model that made it.
CREATE TABLE embedding (
  text_sha256  bytea,
  model        text,
  v            vector(3072) NOT NULL,
  PRIMARY KEY (text_sha256, model)
);
