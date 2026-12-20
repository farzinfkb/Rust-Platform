-- New upload purpose `catalog_video` (product video, public bucket, `catalog.edit`; decisions §88).
ALTER TABLE media DROP CONSTRAINT media_purpose_check;
ALTER TABLE media ADD CONSTRAINT media_purpose_check
    CHECK (purpose IN ('cms_image', 'catalog_image', 'ticket_attachment', 'training_video', 'avatar',
                       'brand_image', 'kyc_document', 'catalog_video'));
