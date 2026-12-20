-- New upload purpose `kyc_document` (identity documents of a KYC submission, private; decisions §64).
ALTER TABLE media DROP CONSTRAINT media_purpose_check;
ALTER TABLE media ADD CONSTRAINT media_purpose_check
    CHECK (purpose IN ('cms_image', 'catalog_image', 'ticket_attachment', 'training_video', 'avatar',
                       'brand_image', 'kyc_document'));
