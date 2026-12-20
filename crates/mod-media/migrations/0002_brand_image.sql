-- New upload purpose `brand_image` (site logo and favicon, public, `settings.manage`).
ALTER TABLE media DROP CONSTRAINT media_purpose_check;
ALTER TABLE media ADD CONSTRAINT media_purpose_check
    CHECK (purpose IN ('cms_image', 'catalog_image', 'ticket_attachment', 'training_video', 'avatar',
                       'brand_image'));
