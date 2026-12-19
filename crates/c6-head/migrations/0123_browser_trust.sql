-- Browser eligibility now uses head-owned session provenance, not grants.
-- Preserve historical dispatch records, without retaining a grant dependency.
ALTER TABLE browser_audit DROP COLUMN grant_id;
