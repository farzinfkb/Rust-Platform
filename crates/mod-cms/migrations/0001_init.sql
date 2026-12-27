-- CMS: entries (article | page | faq_group) per locale, authors, banners, redirects, revisions.
-- Other modules are referenced by id only (created_by / updated_by are user ids).
-- Entry visibility: status 'published', or status 'scheduled' once publish_at has passed.

CREATE TABLE authors (
    id         uuid PRIMARY KEY,
    slug       text NOT NULL,
    name       text NOT NULL,
    bio        text NOT NULL DEFAULT '',
    avatar_url text,
    version    integer NOT NULL DEFAULT 1,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT authors_slug_key UNIQUE (slug)
);

CREATE TABLE entries (
    id                uuid PRIMARY KEY,
    kind              text NOT NULL CHECK (kind IN ('article', 'page', 'faq_group')),
    locale            text NOT NULL CHECK (locale IN ('fa', 'ar', 'en')),
    -- Translations of one piece of content share a group id (one entry per locale).
    translation_group uuid NOT NULL,
    slug              text NOT NULL,
    title             text NOT NULL,
    excerpt           text NOT NULL DEFAULT '',
    -- Raw Markdown; the API never renders HTML.
    body              text NOT NULL DEFAULT '',
    -- faq_group only: [{question, answer}], answers are Markdown.
    faq_items         jsonb NOT NULL DEFAULT '[]',
    meta_title        text,
    meta_description  text,
    canonical_url     text,
    noindex           boolean NOT NULL DEFAULT false,
    og_image_url      text,
    author_id         uuid REFERENCES authors (id),
    status            text NOT NULL DEFAULT 'draft'
                      CHECK (status IN ('draft', 'scheduled', 'published', 'archived')),
    publish_at        timestamptz,
    -- First time the entry went live by hand; kept across unpublish/republish.
    published_at      timestamptz,
    version           integer NOT NULL DEFAULT 1,
    created_by        uuid NOT NULL,
    updated_by        uuid NOT NULL,
    created_at        timestamptz NOT NULL DEFAULT now(),
    updated_at        timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT entries_slug_key UNIQUE (kind, locale, slug),
    CONSTRAINT entries_translation_key UNIQUE (translation_group, locale),
    CHECK (status <> 'scheduled' OR publish_at IS NOT NULL),
    CHECK (status <> 'published' OR published_at IS NOT NULL)
);

CREATE INDEX entries_public_idx ON entries (kind, locale, status, published_at DESC);
CREATE INDEX entries_author_idx ON entries (author_id) WHERE author_id IS NOT NULL;
CREATE INDEX entries_updated_idx ON entries (updated_at DESC);

-- One row per save (create, update, restore). The snapshot holds the content fields only.
CREATE TABLE revisions (
    entry_id      uuid NOT NULL REFERENCES entries (id),
    number        integer NOT NULL,
    snapshot      jsonb NOT NULL,
    created_by    uuid NOT NULL,
    created_at    timestamptz NOT NULL DEFAULT now(),
    restored_from integer,
    PRIMARY KEY (entry_id, number)
);

CREATE TABLE banners (
    id               uuid PRIMARY KEY,
    placement        text NOT NULL,
    locale           text NOT NULL CHECK (locale IN ('fa', 'ar', 'en')),
    image_url        text NOT NULL,
    mobile_image_url text,
    link_url         text,
    alt              text NOT NULL DEFAULT '',
    sort_order       integer NOT NULL DEFAULT 0,
    active           boolean NOT NULL DEFAULT true,
    active_from      timestamptz,
    active_until     timestamptz,
    version          integer NOT NULL DEFAULT 1,
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now(),
    CHECK (active_until IS NULL OR active_from IS NULL OR active_from < active_until)
);

CREATE INDEX banners_lookup_idx ON banners (placement, locale, sort_order);

-- Paths are stored decoded (Persian slugs as Persian), without trailing slash or query.
CREATE TABLE redirects (
    id          uuid PRIMARY KEY,
    from_path   text NOT NULL,
    to_path     text NOT NULL,
    status_code integer NOT NULL DEFAULT 301 CHECK (status_code IN (301, 302)),
    -- true: created by a slug change; false: entered by hand.
    auto        boolean NOT NULL DEFAULT false,
    entry_id    uuid REFERENCES entries (id),
    version     integer NOT NULL DEFAULT 1,
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT redirects_from_key UNIQUE (from_path),
    CHECK (from_path <> to_path)
);

CREATE INDEX redirects_to_idx ON redirects (to_path);
