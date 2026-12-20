-- Profile avatar (decisions §87, AUTH-15): the id of an `avatar` upload in the media module.
-- No foreign key: the media schema is another module's; the id is checked through
-- `ports::media::MediaLookupPort` when it is set and resolved to a URL when it is shown.
ALTER TABLE users ADD COLUMN avatar_media_id uuid;
