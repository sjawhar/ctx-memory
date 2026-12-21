-- The group roles that hold the table grants. None of them signs in: a deployment makes the
-- users it signs in with members through `ctx db migrate --grant <role>=<user>`, so no migration
-- names an account. These comments use no hyphenated word, since the test that no migration
-- names an account reads a hyphenated word as a cloud project id.
--
-- ctx_writer    the server: reads everything; writes the graph, the marker and the embedding
--               cache, and stores a source record a live resolve obtained, with no window.
-- ctx_fetcher   the fetch: reads everything; writes windows, source records, source
--               declarations and the embedding cache.
-- ctx_syncer    the mirror job: does not read the embedding cache. It writes the graph for
--               records of origin reviewed and entities alone, moves the target of any record's
--               link when a reviewed change moves its resolution, and writes the reviewed configuration
--               and the mirror's position. It stores no vector and sets no record's vector
--               hash: a rule over the records that carry a text's hash would check a claim it
--               makes itself, since it could set that hash on a record of its own, store the
--               vector and take the hash off again in one transaction. It writes its records
--               without one, clears the old text's hash when it changes an embedded record's
--               text, and the server's fill loop embeds them.
-- ctx_reader    reads everything and writes nothing.
-- ctx_replayer  what a load and a replay write beside ctx_writer: the reviewed configuration,
--               but no fence, and the mirror's position.
-- ctx_restorer  what the end of a restore sets: the revision sequence, the marker and its page,
--               the mirror's position, and the restoring flag it clears.
--
-- Roles belong to the whole cluster. Reuse only a role with no cluster privileges
-- and no membership in another role. Prevent it from signing in.
DO $$
DECLARE
  candidate name;
  existing pg_catalog.pg_roles%ROWTYPE;
BEGIN
  FOR candidate IN SELECT unnest(ARRAY[
    'ctx_writer', 'ctx_fetcher', 'ctx_syncer', 'ctx_reader', 'ctx_replayer', 'ctx_restorer'
  ]) LOOP
    BEGIN
      CASE candidate
        WHEN 'ctx_writer' THEN CREATE ROLE ctx_writer NOLOGIN;
        WHEN 'ctx_fetcher' THEN CREATE ROLE ctx_fetcher NOLOGIN;
        WHEN 'ctx_syncer' THEN CREATE ROLE ctx_syncer NOLOGIN;
        WHEN 'ctx_reader' THEN CREATE ROLE ctx_reader NOLOGIN;
        WHEN 'ctx_replayer' THEN CREATE ROLE ctx_replayer NOLOGIN;
        WHEN 'ctx_restorer' THEN CREATE ROLE ctx_restorer NOLOGIN;
      END CASE;
    EXCEPTION WHEN duplicate_object OR unique_violation THEN
      SELECT * INTO STRICT existing FROM pg_catalog.pg_roles WHERE rolname = candidate;
      IF existing.rolsuper OR existing.rolbypassrls OR existing.rolcreaterole
        OR existing.rolcreatedb OR existing.rolreplication THEN
        RAISE EXCEPTION '% has cluster privileges', candidate;
      END IF;
      IF EXISTS (SELECT FROM pg_catalog.pg_auth_members WHERE member = existing.oid) THEN
        RAISE EXCEPTION '% belongs to another role', candidate;
      END IF;
      IF existing.rolcanlogin THEN
        CASE candidate
          WHEN 'ctx_writer' THEN ALTER ROLE ctx_writer NOLOGIN;
          WHEN 'ctx_fetcher' THEN ALTER ROLE ctx_fetcher NOLOGIN;
          WHEN 'ctx_syncer' THEN ALTER ROLE ctx_syncer NOLOGIN;
          WHEN 'ctx_reader' THEN ALTER ROLE ctx_reader NOLOGIN;
          WHEN 'ctx_replayer' THEN ALTER ROLE ctx_replayer NOLOGIN;
          WHEN 'ctx_restorer' THEN ALTER ROLE ctx_restorer NOLOGIN;
        END CASE;
      END IF;
    END;
  END LOOP;
END $$;

-- The mirror does not read the embedding cache.
GRANT SELECT ON
  schema_migration, revision, graph_head, record, link, record_cite, revision_file,
  config_file, config_state, mirror_position, marker, marker_page, marker_event,
  fetch_window, source_record, source_declaration
  TO ctx_writer, ctx_fetcher, ctx_syncer, ctx_reader;
GRANT SELECT ON embedding TO ctx_writer, ctx_fetcher, ctx_reader;

-- The graph, written by the server and, for its own origins, by the mirror job.
GRANT INSERT ON revision, revision_file TO ctx_writer, ctx_syncer;
GRANT INSERT, UPDATE ON graph_head TO ctx_writer, ctx_syncer;
GRANT INSERT, UPDATE, DELETE ON record, link, record_cite TO ctx_writer;
GRANT INSERT, UPDATE, DELETE ON record_cite TO ctx_syncer;
GRANT DELETE,
      INSERT (path, raw, sha256, origin, revision_id, derive_version, frontmatter, front_error,
              tier, s_title, s_quote, s_statement, s_aliases, s_attributes, s_body),
      UPDATE (path, raw, sha256, origin, revision_id, derive_version, frontmatter, front_error,
              tier, s_title, s_quote, s_statement, s_aliases, s_attributes, s_body,
              embed_sha256, embed_model)
  ON record TO ctx_syncer;
GRANT INSERT, DELETE, UPDATE (target_id) ON link TO ctx_syncer;
GRANT USAGE ON SEQUENCE revision_id_seq TO ctx_writer, ctx_syncer;

-- The marker and the embedding cache, written by the server; a live resolve's source record,
-- which carries no window because window_id is not among its columns.
GRANT INSERT, UPDATE ON marker, marker_page TO ctx_writer;
GRANT INSERT ON marker_event TO ctx_writer;
GRANT INSERT ON embedding TO ctx_writer, ctx_fetcher;
GRANT INSERT (pointer, version, scheme, source, stream, thread, thread_key, ts, fetched_at,
              last_seen, json)
  ON source_record TO ctx_writer;

-- Windows and source records, written by the fetch.
GRANT INSERT ON fetch_window TO ctx_fetcher;
GRANT INSERT, UPDATE (last_seen) ON source_record TO ctx_fetcher;
GRANT INSERT, UPDATE ON source_declaration TO ctx_fetcher;

-- The reviewed configuration and the mirror's position, but neither fence column.
GRANT SELECT, INSERT, UPDATE, DELETE ON config_file TO ctx_syncer, ctx_replayer;
GRANT SELECT, INSERT (one, git_commit, blocked), UPDATE (git_commit, blocked)
  ON config_state TO ctx_syncer, ctx_replayer;
GRANT SELECT, INSERT, UPDATE ON mirror_position TO ctx_syncer, ctx_replayer;

-- The end of a restore.
GRANT UPDATE ON SEQUENCE revision_id_seq TO ctx_restorer;
GRANT SELECT, UPDATE ON marker, marker_page, mirror_position TO ctx_restorer;
GRANT SELECT, UPDATE (restoring) ON config_state TO ctx_restorer;

-- Row level security on records and revisions, on the rows that hang from them (a record's
-- links and citations, and a revision's files), and on the vectors. It takes nothing from reads
-- and nothing from ctx_writer or, for vectors, ctx_fetcher. From ctx_syncer it takes every
-- record but those of origin reviewed and entities, the links and citations of those other
-- records but the target of a link, every revision but those of kind config and entities, and
-- the files of those other revisions and of a server record. The other roles hold no write
-- grant on any of these tables.
ALTER TABLE record ENABLE ROW LEVEL SECURITY;
ALTER TABLE revision ENABLE ROW LEVEL SECURITY;
ALTER TABLE link ENABLE ROW LEVEL SECURITY;
ALTER TABLE record_cite ENABLE ROW LEVEL SECURITY;
ALTER TABLE revision_file ENABLE ROW LEVEL SECURITY;
ALTER TABLE embedding ENABLE ROW LEVEL SECURITY;

CREATE POLICY ctx_read ON record FOR SELECT USING (true);
CREATE POLICY ctx_read ON revision FOR SELECT USING (true);
CREATE POLICY ctx_read ON link FOR SELECT USING (true);
CREATE POLICY ctx_read ON record_cite FOR SELECT USING (true);
CREATE POLICY ctx_read ON revision_file FOR SELECT USING (true);
CREATE POLICY ctx_read ON embedding FOR SELECT USING (true);
CREATE POLICY ctx_writer_all ON record FOR ALL TO ctx_writer USING (true) WITH CHECK (true);
CREATE POLICY ctx_writer_all ON revision FOR ALL TO ctx_writer USING (true) WITH CHECK (true);
CREATE POLICY ctx_writer_all ON link FOR ALL TO ctx_writer USING (true) WITH CHECK (true);
CREATE POLICY ctx_writer_all ON record_cite FOR ALL TO ctx_writer USING (true) WITH CHECK (true);
CREATE POLICY ctx_writer_all ON revision_file FOR ALL TO ctx_writer USING (true) WITH CHECK (true);
CREATE POLICY ctx_writer_all ON embedding FOR ALL TO ctx_writer USING (true) WITH CHECK (true);
CREATE POLICY ctx_fetcher_all ON embedding FOR ALL TO ctx_fetcher USING (true) WITH CHECK (true);
CREATE POLICY ctx_syncer_origins ON record FOR ALL TO ctx_syncer
  USING (origin IN ('reviewed', 'entities'))
  WITH CHECK (origin IN ('reviewed', 'entities') AND embed_sha256 IS NULL AND embed_model IS NULL);
CREATE POLICY ctx_syncer_origins ON revision FOR INSERT TO ctx_syncer
  WITH CHECK (kind IN ('config', 'entities'));
CREATE POLICY ctx_syncer_origins ON link FOR ALL TO ctx_syncer
  USING (EXISTS (SELECT 1 FROM record r
                  WHERE r.id = link.source_id AND r.origin IN ('reviewed', 'entities')))
  WITH CHECK (EXISTS (SELECT 1 FROM record r
                       WHERE r.id = link.source_id AND r.origin IN ('reviewed', 'entities')));
CREATE POLICY ctx_syncer_resolve ON link FOR UPDATE TO ctx_syncer USING (true) WITH CHECK (true);
CREATE POLICY ctx_syncer_origins ON record_cite FOR ALL TO ctx_syncer
  USING (EXISTS (SELECT 1 FROM record r
                  WHERE r.id = record_cite.record_id AND r.origin IN ('reviewed', 'entities')))
  WITH CHECK (EXISTS (SELECT 1 FROM record r
                       WHERE r.id = record_cite.record_id AND r.origin IN ('reviewed', 'entities')));
CREATE POLICY ctx_syncer_origins ON revision_file FOR INSERT TO ctx_syncer
  WITH CHECK (EXISTS (SELECT 1 FROM revision v
                       WHERE v.id = revision_file.revision_id AND v.kind IN ('config', 'entities'))
              AND NOT EXISTS (SELECT 1 FROM record r
                               WHERE r.path = revision_file.path AND r.origin = 'server'));
