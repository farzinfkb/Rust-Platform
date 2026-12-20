-- Product images get icon-sized renditions (128/256/512/1024, decisions §122). Images whose
-- renditions were made with the earlier widths are queued again: the sweep picks up a NULL state,
-- and the job replaces the old renditions and deletes their files.
UPDATE media m SET variants_state = NULL
 WHERE m.purpose = 'catalog_image'
   AND m.variants_state = 'done'
   AND NOT EXISTS (SELECT 1 FROM variants v WHERE v.media_id = m.id AND v.width = 128);
