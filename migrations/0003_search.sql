-- Search: a BM25 index on each search field of a record.

CREATE EXTENSION IF NOT EXISTS pg_textsearch;
CREATE EXTENSION IF NOT EXISTS unaccent;

-- The simple parser with accents taken off and no stemming, as SQLite's unicode61 tokenizer
-- reads text. pg_textsearch finds a text_config by its schema, not by the search path, so the
-- configuration is named with its schema.
CREATE TEXT SEARCH CONFIGURATION public.ctx_simple (COPY = simple);
ALTER TEXT SEARCH CONFIGURATION public.ctx_simple
  ALTER MAPPING FOR asciiword, asciihword, hword_asciipart, word, hword, hword_part,
                    numword, numhword, hword_numpart
  WITH unaccent, simple;

CREATE INDEX record_s_title_bm25 ON record USING bm25 (s_title)
  WITH (text_config = 'public.ctx_simple');
CREATE INDEX record_s_quote_bm25 ON record USING bm25 (s_quote)
  WITH (text_config = 'public.ctx_simple');
CREATE INDEX record_s_statement_bm25 ON record USING bm25 (s_statement)
  WITH (text_config = 'public.ctx_simple');
CREATE INDEX record_s_aliases_bm25 ON record USING bm25 (s_aliases)
  WITH (text_config = 'public.ctx_simple');
CREATE INDEX record_s_attributes_bm25 ON record USING bm25 (s_attributes)
  WITH (text_config = 'public.ctx_simple');
CREATE INDEX record_s_body_bm25 ON record USING bm25 (s_body)
  WITH (text_config = 'public.ctx_simple');
