-- New upload purpose `chat_attachment` (staff chat files, private, channel members only;
-- decisions §106.4).
ALTER TABLE media DROP CONSTRAINT media_purpose_check;
ALTER TABLE media ADD CONSTRAINT media_purpose_check
    CHECK (purpose IN ('cms_image', 'catalog_image', 'ticket_attachment', 'training_video', 'avatar',
                       'brand_image', 'kyc_document', 'catalog_video', 'chat_attachment'));
