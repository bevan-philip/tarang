-- no-transaction

-- An article is identified by its guid within its feed, as the RSS and Atom
-- specs define it. A url may repeat, both across feeds and within one. SQLite
-- can't drop a column's UNIQUE, so this is a table rebuild.

PRAGMA foreign_keys=OFF;

BEGIN TRANSACTION;

CREATE TABLE article_new (
    pk           INTEGER PRIMARY KEY AUTOINCREMENT,
    feed         INTEGER NOT NULL REFERENCES feed (pk) ON DELETE CASCADE,
    url          TEXT    NOT NULL,
    content      TEXT    NOT NULL DEFAULT '',
    published_at INTEGER          DEFAULT NULL,
    retrieved_at INTEGER NOT NULL DEFAULT (unixepoch()),
    title        TEXT             DEFAULT NULL,
    summary      TEXT             DEFAULT NULL,
    guid         TEXT    NOT NULL DEFAULT ''
) STRICT;

INSERT INTO article_new (pk, feed, url, content, published_at, retrieved_at, title, summary, guid)
SELECT pk, feed, url, content, published_at, retrieved_at, title, summary, guid FROM article;

-- Keep AUTOINCREMENT's high-water mark, so pks of deleted articles (which
-- GReader clients have seen as item ids) are never handed out again.
DELETE FROM sqlite_sequence WHERE name = 'article_new';
INSERT INTO sqlite_sequence (name, seq)
SELECT 'article_new', seq FROM sqlite_sequence WHERE name = 'article';

DROP TABLE article;
ALTER TABLE article_new RENAME TO article;
CREATE INDEX idx_article_feed_published ON article (feed, published_at DESC);
CREATE INDEX idx_article_published      ON article (published_at DESC);
CREATE UNIQUE INDEX idx_article_feed_guid ON article (feed, guid);

PRAGMA foreign_key_check;

COMMIT;

PRAGMA foreign_keys=ON;
