-- Rendition policy v2: every rendition is kept, so both formats have the same widths (v1 dropped
-- a rendition not smaller than the original, per format, which left WebP with fewer widths than
-- AVIF). Only the variants job sets 'done', so these are exactly the images it processed; the
-- sweep picks up a NULL state and queues them under the new key (`:v2`), and the job replaces the
-- old renditions and deletes their files. Images with no rendition left at all are redone too.
UPDATE media SET variants_state = NULL WHERE variants_state = 'done';
