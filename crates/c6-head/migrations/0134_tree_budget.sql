-- Independent of session ownership: template_start can cross realms and
-- must not confer parent access, trust or control on its caller.
CREATE TABLE tree_starts (
    child TEXT PRIMARY KEY,
    root TEXT NOT NULL,
    depth INTEGER NOT NULL,
    started INTEGER NOT NULL,
    brief BLOB NOT NULL
);
CREATE INDEX tree_starts_root ON tree_starts(root, started);

WITH RECURSIVE tree(child, root, depth, started) AS (
    SELECT id, id, 0, created_at FROM sessions WHERE parent_call_id IS NULL
    UNION ALL
    SELECT s.id, t.root, t.depth+1, s.created_at FROM sessions s
    JOIN tree t ON s.parent_id=t.child WHERE s.parent_call_id IS NOT NULL
)
INSERT INTO tree_starts SELECT child, root, depth, started, X'' FROM tree WHERE depth>0;

-- Count local children from older workers that didn't preflight their Task.
-- Never reject a journal upload: this work has already started.
CREATE TRIGGER tree_observe_child AFTER INSERT ON sessions
WHEN NEW.parent_call_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM tree_starts WHERE child=NEW.id)
BEGIN
    INSERT INTO tree_starts(child, root, depth, started, brief)
    SELECT NEW.id, COALESCE(p.root, NEW.parent_id), COALESCE(p.depth, 0)+1, NEW.created_at, X''
    FROM (SELECT 1) LEFT JOIN tree_starts p ON p.child=NEW.parent_id
    WHERE NEW.parent_id IS NOT NULL;
END;
