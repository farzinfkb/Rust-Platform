-- Run in one transaction by the tenant install. `{role}` is a validated identifier.
--
-- Every start runs this file, so during a rolling deploy a restarting old binary puts its own
-- function bodies back. A change to a body must therefore work with the previous release too, or
-- the function gets a new name.
CREATE SCHEMA IF NOT EXISTS kit;

CREATE OR REPLACE FUNCTION kit.tenant_role() RETURNS name
  LANGUAGE sql IMMUTABLE PARALLEL SAFE
  AS $$ SELECT '{role}'::pg_catalog.name $$;

-- Unset or empty gives NULL, which equals nothing; a malformed value raises.
CREATE OR REPLACE FUNCTION kit.current_scope() RETURNS uuid
  LANGUAGE sql STABLE PARALLEL SAFE
  AS $$ SELECT nullif(pg_catalog.current_setting('app.scope_id', true), '')::pg_catalog.uuid $$;

CREATE OR REPLACE FUNCTION kit.enable_tenant_rls(tbl regclass, scope_column text DEFAULT 'scope_id')
  RETURNS void LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  schema_name name;
BEGIN
  SELECT n.nspname INTO STRICT schema_name
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = tbl;
  IF schema_name = 'kit' THEN
    RAISE EXCEPTION 'tables in schema kit are never tenant tables';
  END IF;
  EXECUTE format('ALTER TABLE %s ENABLE ROW LEVEL SECURITY', tbl);
  EXECUTE format('ALTER TABLE %s FORCE ROW LEVEL SECURITY', tbl);
  EXECUTE format('DROP POLICY IF EXISTS kit_scope ON %s', tbl);
  EXECUTE format(
    'CREATE POLICY kit_scope ON %s FOR ALL TO %I
       USING (%I = kit.current_scope()) WITH CHECK (%I = kit.current_scope())',
    tbl, kit.tenant_role(), scope_column, scope_column);
  EXECUTE format('GRANT SELECT, INSERT, UPDATE, DELETE ON %s TO %I', tbl, kit.tenant_role());
  EXECUTE format('GRANT USAGE ON SCHEMA %I TO %I', schema_name, kit.tenant_role());
END $$;

CREATE OR REPLACE FUNCTION kit.grant_tenant_read(tbl regclass, cols text[])
  RETURNS void LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  schema_name name;
  column_list text;
BEGIN
  SELECT n.nspname INTO STRICT schema_name
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = tbl;
  IF schema_name = 'kit' THEN
    RAISE EXCEPTION 'tables in schema kit are never readable by the tenant role';
  END IF;
  SELECT string_agg(quote_ident(col), ', ') INTO column_list FROM unnest(cols) AS col;
  IF column_list IS NULL THEN
    RAISE EXCEPTION 'name at least one column';
  END IF;
  EXECUTE format('GRANT SELECT (%s) ON %s TO %I', column_list, tbl, kit.tenant_role());
  EXECUTE format('GRANT USAGE ON SCHEMA %I TO %I', schema_name, kit.tenant_role());
END $$;

-- `USAGE` allows `nextval` and not `setval`. Only sequences a named table owns (serial and identity
-- columns), so a sequence of a global table is never granted by accident.
CREATE OR REPLACE FUNCTION kit.grant_tenant_sequences(tables regclass[])
  RETURNS void LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
DECLARE
  tbl regclass;
  sequence_name regclass;
  schema_name name;
BEGIN
  IF coalesce(cardinality(tables), 0) = 0 THEN
    RAISE EXCEPTION 'name at least one table';
  END IF;
  FOREACH tbl IN ARRAY tables LOOP
    FOR sequence_name, schema_name IN
      SELECT s.oid::regclass, n.nspname
        FROM pg_depend d
        JOIN pg_class s ON s.oid = d.objid AND s.relkind = 'S'
        JOIN pg_namespace n ON n.oid = s.relnamespace
       WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass
         AND d.refobjid = tbl AND d.deptype IN ('a', 'i')
    LOOP
      IF schema_name = 'kit' THEN
        RAISE EXCEPTION 'sequences in schema kit are never usable by the tenant role';
      END IF;
      EXECUTE format('GRANT USAGE ON SEQUENCE %s TO %I', sequence_name, kit.tenant_role());
    END LOOP;
    IF NOT FOUND THEN
      RAISE EXCEPTION 'table % owns no sequence', tbl;
    END IF;
  END LOOP;
END $$;

-- Functions are executable by PUBLIC by default. The admin helpers are for migrations only, and
-- the scope function only for the tenant role and the owner.
REVOKE ALL ON FUNCTION kit.tenant_role() FROM PUBLIC;
REVOKE ALL ON FUNCTION kit.current_scope() FROM PUBLIC;
REVOKE ALL ON FUNCTION kit.enable_tenant_rls(regclass, text) FROM PUBLIC;
REVOKE ALL ON FUNCTION kit.grant_tenant_read(regclass, text[]) FROM PUBLIC;
REVOKE ALL ON FUNCTION kit.grant_tenant_sequences(regclass[]) FROM PUBLIC;

-- The only things the tenant role gets in `kit`: the schema itself and the scope function.
GRANT USAGE ON SCHEMA kit TO "{role}";
GRANT EXECUTE ON FUNCTION kit.current_scope() TO "{role}";
