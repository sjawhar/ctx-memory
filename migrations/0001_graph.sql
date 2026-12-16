-- The graph: records, their links and citations, and the history of every change.
-- `ctx db migrate` applies each migration once, in its own transaction, and refuses an applied
-- migration whose text changed: a change to the schema is a new migration.

-- One row per change: the history git keeps for a tree of files. Ids come from revision_id_seq
-- and are given under the graph write lock, so commit order is id order.
CREATE TABLE revision (
  id            bigint PRIMARY KEY,
  at            timestamptz NOT NULL DEFAULT now(),
  author_name   text NOT NULL,
  author_email  text NOT NULL,
  session       text,
  kind          text NOT NULL CHECK (kind IN ('write', 'replay', 'load', 'config', 'entities')),
  subject       text NOT NULL,
  -- The commit of the tree's repository that a load, replay or configuration copy read.
  git_commit    text
);
CREATE SEQUENCE revision_id_seq AS bigint OWNED BY revision.id;

-- The revision the graph stands at: one row.
CREATE TABLE graph_head (
  one          boolean PRIMARY KEY DEFAULT true CHECK (one),
  revision_id  bigint NOT NULL REFERENCES revision
);

CREATE TABLE record (
  id             bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  path           text NOT NULL UNIQUE,
  -- The whole file, byte for byte, and the SHA-256 of its bytes, which the write path sets.
  raw            text NOT NULL,
  sha256         bytea NOT NULL,
  origin         text NOT NULL CHECK (origin IN ('server', 'reviewed', 'entities')),
  revision_id    bigint NOT NULL REFERENCES revision,
  -- Derived from raw by ctx's own code; derive_version names the version of that code.
  derive_version int NOT NULL,
  frontmatter    jsonb NOT NULL,
  front_error    text,
  tier           smallint,
  -- The search fields, one BM25 index each (0003_search.sql).
  s_title        text NOT NULL,
  s_quote        text NOT NULL,
  s_statement    text NOT NULL,
  s_aliases      text NOT NULL,
  s_attributes   text NOT NULL,
  s_body         text NOT NULL,
  -- The hash of the text the record's vector was made from, and the model; NULL until embedded.
  embed_sha256   bytea,
  embed_model    text
);

-- Each wikilink, resolved over the whole graph. A link that resolves to no record or to several
-- cannot be stored. The key is NO ACTION and deferred, because PostgreSQL defers only NO ACTION:
-- a change that deletes a record and rewrites the page that linked it commits.
CREATE TABLE link (
  source_id    bigint NOT NULL REFERENCES record ON DELETE CASCADE,
  ordinal      int NOT NULL,
  target_text  text NOT NULL,
  target_id    bigint NOT NULL REFERENCES record ON DELETE NO ACTION DEFERRABLE INITIALLY DEFERRED,
  PRIMARY KEY (source_id, ordinal)
);
CREATE INDEX link_target ON link (target_id);

-- Every pointer a record cites, with the thread it belongs to.
CREATE TABLE record_cite (
  record_id   bigint NOT NULL REFERENCES record ON DELETE CASCADE,
  pointer     text NOT NULL,
  thread_key  text,
  PRIMARY KEY (record_id, pointer)
);
CREATE INDEX record_cite_thread ON record_cite (thread_key);

-- What each revision did to each path. A NULL before_sha256 is a created file; a NULL
-- after_sha256 and after_raw are a deleted one.
CREATE TABLE revision_file (
  revision_id    bigint NOT NULL REFERENCES revision,
  path           text NOT NULL,
  before_sha256  bytea,
  after_sha256   bytea,
  after_raw      text,
  diff           text NOT NULL,
  PRIMARY KEY (revision_id, path)
);

-- The reviewed configuration files, copied from the tree's repository.
CREATE TABLE config_file (
  path         text PRIMARY KEY,
  raw          text NOT NULL,
  revision_id  bigint NOT NULL REFERENCES revision
);

CREATE TABLE config_state (
  one         boolean PRIMARY KEY DEFAULT true CHECK (one),
  -- The commit whose reviewed files config_file holds.
  git_commit  text NOT NULL,
  -- The findings of a refused configuration copy or rederive.
  blocked     jsonb,
  -- Set, every write is refused: a cutover, a rollback or a restore holds the graph still.
  fenced_by   text,
  -- Set by a restore's fence; only the end of the restore clears it.
  restoring   boolean NOT NULL DEFAULT false
);

-- Where each branch of the Markdown mirror stands: the last revision it holds, and that commit.
CREATE TABLE mirror_position (
  branch       text PRIMARY KEY,
  revision_id  bigint NOT NULL REFERENCES revision,
  git_commit   text NOT NULL,
  at           timestamptz NOT NULL DEFAULT now()
);

-- The agent marker and its page, each one row in the JSON of its file, and each move of them.
CREATE TABLE marker (
  one   boolean PRIMARY KEY DEFAULT true CHECK (one),
  body  jsonb NOT NULL
);
CREATE TABLE marker_page (
  one   boolean PRIMARY KEY DEFAULT true CHECK (one),
  body  jsonb NOT NULL
);
CREATE TABLE marker_event (
  id       bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  at       timestamptz NOT NULL DEFAULT now(),
  caller   text NOT NULL,
  session  text,
  route    text NOT NULL,
  body     jsonb NOT NULL
);
