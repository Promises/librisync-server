-- PDF supplements (Audible companion PDFs).
--
-- A queue row is a book download ('book') or the fetch of a downloaded book's PDF
-- supplement alone ('supplement': back-fill of books downloaded before PDFs were wanted).
-- Both go through the same dispatcher and licence pacing.
ALTER TABLE queue ADD COLUMN kind TEXT NOT NULL DEFAULT 'book';

-- What became of a downloaded book's PDF supplement. Kept here, not in the core's
-- UserDefinedItems.pdf_status: the core's sync rewrites that column as the library
-- listing changes, and the app owns it.
--   NULL     not tried (the book has none, PDFs were off, or it predates this column)
--   'saved'  in the book's folder as `<file stem>.pdf`
--   'none'   Audible granted a licence without a PDF link: it has none to give (never
--            retried automatically; a new download of the book tries again)
--   'failed' the fetch failed; back-fill retries it a few times, a day apart
ALTER TABLE downloads ADD COLUMN pdf_status TEXT;
ALTER TABLE downloads ADD COLUMN pdf_attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE downloads ADD COLUMN pdf_checked_at TEXT;
ALTER TABLE downloads ADD COLUMN pdf_error TEXT;
