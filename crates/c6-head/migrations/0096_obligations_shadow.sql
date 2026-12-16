-- No delivery authority in the shadow projection. NULL next_action_at keeps
-- imports and old-worker commands out of the dispatcher.
CREATE TABLE obligations (
    realm TEXT NOT NULL,
    id TEXT PRIMARY KEY NOT NULL DEFAULT (lower(hex(randomblob(16)))),
    kind TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    owner_session_id TEXT,
    owner_role TEXT,
    owner_epoch INTEGER,
    waiter_type TEXT NOT NULL,
    waiter_id TEXT NOT NULL,
    project_id TEXT,
    work_id TEXT,
    subject_refs TEXT NOT NULL CHECK(json_valid(subject_refs)),
    state TEXT NOT NULL DEFAULT 'created' CHECK(state IN ('created','started','finished','delivered','acknowledged','abandoned')),
    outcome TEXT,
    created_at INTEGER NOT NULL,
    started_at INTEGER,
    finished_at INTEGER,
    delivered_at INTEGER,
    acknowledged_at INTEGER,
    abandoned_at INTEGER,
    state_since INTEGER NOT NULL,
    deadline_at INTEGER,
    budget_ms INTEGER,
    budget_basis TEXT NOT NULL,
    next_action_at INTEGER,
    episode INTEGER NOT NULL DEFAULT 0,
    escalation_level INTEGER NOT NULL DEFAULT 0,
    delivery_attempts INTEGER NOT NULL DEFAULT 0,
    last_attempt_at INTEGER,
    last_error TEXT,
    revision INTEGER NOT NULL DEFAULT 1,
    import_grace_until INTEGER,
    UNIQUE(realm,kind,idempotency_key)
);
CREATE INDEX obligations_owner ON obligations(realm,owner_session_id,deadline_at) WHERE state NOT IN ('acknowledged','abandoned');
CREATE INDEX obligations_waiter ON obligations(realm,waiter_type,waiter_id,deadline_at) WHERE state NOT IN ('acknowledged','abandoned');
CREATE INDEX obligations_project ON obligations(realm,project_id,deadline_at) WHERE state NOT IN ('acknowledged','abandoned');
CREATE INDEX obligations_due ON obligations(next_action_at) WHERE next_action_at IS NOT NULL;
CREATE TABLE obligation_events (
    obligation_id TEXT NOT NULL REFERENCES obligations(id) ON DELETE CASCADE,
    source_event TEXT NOT NULL,
    stage TEXT NOT NULL,
    at INTEGER NOT NULL,
    evidence_ref TEXT NOT NULL,
    PRIMARY KEY(obligation_id,source_event)
);
CREATE TABLE obligation_outbox (
    id TEXT PRIMARY KEY NOT NULL DEFAULT (lower(hex(randomblob(16)))),
    obligation_id TEXT NOT NULL REFERENCES obligations(id) ON DELETE CASCADE,
    episode INTEGER NOT NULL,
    audience TEXT NOT NULL,
    intent TEXT NOT NULL,
    revision INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending',
    lease_until INTEGER,
    next_action_at INTEGER,
    receipt_ref TEXT,
    UNIQUE(obligation_id,episode,intent,audience)
);
CREATE INDEX obligation_dispatch ON obligation_outbox(state,next_action_at,lease_until);
CREATE TABLE obligation_delegation_keys(command_id TEXT PRIMARY KEY NOT NULL, source_id TEXT NOT NULL);
CREATE INDEX obligation_original_input ON obligation_delegation_keys(source_id);
-- Store::release_held deletes and reinserts commands in queue order.
CREATE TRIGGER obligations_release AFTER INSERT ON commands WHEN NEW.state='pending' BEGIN
    UPDATE obligations SET budget_basis='exact_start_unavailable',revision=revision+1
    WHERE realm=(SELECT realm FROM sessions WHERE id=NEW.session_id) AND kind='command' AND idempotency_key=NEW.id
      AND state='created' AND budget_basis='held';
END;

-- Capture work from the same authoritative links as work::session_tags.
-- Resolve a child via its root, never via free-form labels or another realm.
CREATE TRIGGER obligations_admitted AFTER INSERT ON obligations BEGIN
    UPDATE obligations SET work_id = (
        SELECT r.id FROM records r JOIN json_each(r.fields,'$.attached') a
        JOIN sessions s ON s.realm = r.realm AND s.id = NEW.owner_session_id
        WHERE r.realm = NEW.realm AND r.collection = 'work' AND json_extract(r.fields,'$.status') = 'open'
          AND json_extract(a.value,'$.ref') = 'session:' || coalesce(s.root_id,s.id)
        ORDER BY r.updated_at DESC,r.id LIMIT 1
    ) WHERE id = NEW.id AND work_id IS NULL AND NEW.owner_session_id IS NOT NULL;
    UPDATE obligations SET project_id = CASE WHEN work_id IS NOT NULL THEN (
        SELECT p.id FROM records r JOIN records p ON p.realm = r.realm AND p.collection = 'projects'
          AND p.id = json_extract(r.fields,'$.project') WHERE r.collection = 'work' AND r.realm = NEW.realm AND r.id = obligations.work_id
    ) ELSE (
        SELECT r.id FROM records r JOIN json_each(r.fields,'$.sessions') q
        JOIN sessions s ON s.realm = r.realm AND s.id = NEW.owner_session_id
        WHERE r.realm = NEW.realm AND r.collection = 'projects' AND json_extract(q.value,'$.session') = coalesce(s.root_id,s.id)
        ORDER BY r.updated_at DESC,r.id LIMIT 1
    ) END WHERE id = NEW.id AND project_id IS NULL AND NEW.owner_session_id IS NOT NULL;
    INSERT INTO obligation_events VALUES(NEW.id,'admission','created',NEW.created_at,NEW.subject_refs);
END;
CREATE TRIGGER obligations_rebind AFTER UPDATE OF ownership_epoch ON sessions WHEN NEW.ownership_epoch > OLD.ownership_epoch BEGIN
    UPDATE obligations SET owner_epoch = NEW.ownership_epoch, revision = revision + 1
    WHERE realm = NEW.realm AND owner_session_id = NEW.id AND owner_epoch = OLD.ownership_epoch AND state NOT IN ('acknowledged','abandoned');
END;
CREATE TRIGGER obligations_erase AFTER DELETE ON sessions BEGIN
    DELETE FROM obligation_delegation_keys WHERE source_id IN (SELECT idempotency_key FROM obligations
        WHERE realm = OLD.realm AND kind = 'subagent' AND (owner_session_id = OLD.id OR waiter_id = OLD.id));
    DELETE FROM obligations WHERE realm = OLD.realm AND (owner_session_id = OLD.id OR (waiter_type = 'session' AND waiter_id = OLD.id));
END;

-- A delegation command can be renamed after admission (local loss repair).
-- Keep the original source key and resolve later reports through this alias.
CREATE TRIGGER obligations_rename AFTER UPDATE OF command_id ON remote_delegations BEGIN
    UPDATE obligation_delegation_keys SET command_id = NEW.command_id WHERE command_id = OLD.command_id;
END;
CREATE VIEW obligation_waits AS
SELECT d.rowid AS cursor_id, p.realm, d.command_id, d.child_id, d.parent_id, d.call_id, d.created_at,
       c.agent AS role, c.ownership_epoch AS epoch, coalesce(k.source_id,d.command_id) AS source_id
FROM remote_delegations d JOIN sessions p ON p.id = d.parent_id
LEFT JOIN sessions c ON c.id = d.child_id LEFT JOIN obligation_delegation_keys k ON k.command_id = d.command_id
WHERE d.state = 'waiting' AND (c.id IS NULL OR (c.realm = p.realm AND c.parent_id = p.id));
CREATE TRIGGER obligations_wait AFTER INSERT ON remote_delegations WHEN NEW.state = 'waiting' BEGIN
    INSERT INTO obligation_delegation_keys SELECT NEW.command_id,NEW.command_id
    WHERE NOT EXISTS(SELECT 1 FROM obligation_delegation_keys WHERE command_id=NEW.command_id);
    INSERT OR IGNORE INTO obligations(realm,kind,idempotency_key,owner_session_id,owner_role,owner_epoch,waiter_type,waiter_id,
                                      subject_refs,created_at,state_since,budget_basis)
    SELECT realm,'subagent',source_id,child_id,role,epoch,'session',parent_id,json_object('input',source_id,'call',call_id),
           created_at,created_at,'legacy_report' FROM obligation_waits w WHERE command_id = NEW.command_id
           AND NOT EXISTS(SELECT 1 FROM obligations o WHERE o.realm=w.realm AND o.kind='subagent' AND o.idempotency_key=w.source_id);
END;
CREATE TRIGGER obligations_bind_child AFTER INSERT ON sessions WHEN NEW.parent_id IS NOT NULL BEGIN
    UPDATE obligations SET owner_epoch = NEW.ownership_epoch, owner_role = NEW.agent, revision = revision + 1
    WHERE realm = NEW.realm AND owner_session_id = NEW.id AND owner_epoch IS NULL AND kind = 'subagent'
      AND waiter_id = NEW.parent_id AND state NOT IN ('acknowledged','abandoned');
END;
-- 'reported' alone can mean enqueue, not consumption. Preserve the fact
-- without minting a destination receipt or guessing a worker timestamp.
CREATE TRIGGER obligations_report AFTER UPDATE OF state ON remote_delegations WHEN OLD.state = 'waiting' AND NEW.state = 'reported' BEGIN
    INSERT OR IGNORE INTO obligation_events
    SELECT o.id,'legacy:reported','legacy_reported',CAST((julianday('now')-2440587.5)*86400000 AS INTEGER),NEW.command_id
    FROM obligations o JOIN sessions p ON p.id = NEW.parent_id AND p.realm = o.realm
    JOIN obligation_delegation_keys k ON k.command_id = NEW.command_id AND k.source_id = o.idempotency_key
    WHERE o.kind = 'subagent' AND o.owner_session_id = NEW.child_id AND o.waiter_id = NEW.parent_id;
END;

CREATE TRIGGER obligations_card AFTER INSERT ON decisions WHEN NEW.state IN ('open','snoozed') BEGIN
    INSERT INTO obligations(realm,kind,idempotency_key,owner_session_id,owner_role,owner_epoch,waiter_type,waiter_id,
                            subject_refs,created_at,state_since,budget_basis,deadline_at,state,started_at)
    SELECT NEW.realm,'decision',CAST(NEW.id AS TEXT),s.id,s.agent,s.ownership_epoch,
           CASE WHEN s.id IS NULL THEN 'user' ELSE 'session' END,coalesce(s.id,'user'),json_object('decision',NEW.id),
           NEW.created_at,NEW.created_at,'card',NEW.deadline,'started',NEW.created_at
    FROM (SELECT 1) LEFT JOIN sessions s ON s.realm = NEW.realm AND s.id = json_extract(NEW.context,'$.session');
END;
CREATE TRIGGER obligations_published AFTER INSERT ON obligations WHEN NEW.kind = 'decision' BEGIN
    INSERT INTO obligation_events VALUES(NEW.id,'publication','started',NEW.started_at,NEW.subject_refs);
END;
CREATE TABLE obligations_backfill(source TEXT PRIMARY KEY NOT NULL, cursor_id INTEGER NOT NULL);
INSERT INTO obligations_backfill VALUES ('commands',0),('delegations',0),('decisions',0);
