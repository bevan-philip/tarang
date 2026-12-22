-- Summaries used to be stored as the feed sent them, often the whole article
-- and often HTML. They are now short plain-text excerpts, which SQL can't
-- derive from HTML, so clear any that are long or might hold markup.
UPDATE article SET summary = NULL
WHERE length(summary) > 300 OR summary LIKE '%<%' OR summary LIKE '%&%';

-- Make every feed send its articles again, instead of answering 304, so that
-- the ones it still lists get an excerpt.
UPDATE feed SET etag = NULL, last_modified = NULL;
