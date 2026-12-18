-- Cards remain the sole deadline/default/notification driver. Project their
-- committed disposition, including close_row paths which have no answer.
CREATE TRIGGER obligations_card_changed AFTER UPDATE OF state,deadline ON decisions BEGIN
    UPDATE obligations SET deadline_at=NEW.deadline,revision=revision+1
      WHERE realm=NEW.realm AND kind='decision' AND idempotency_key=CAST(NEW.id AS TEXT)
        AND NEW.state IN ('open','snoozed') AND OLD.state IN ('open','snoozed');
    -- An explicit reopen creates a new episode, not an inference from a nudge.
    UPDATE obligations SET state='started',outcome=NULL,started_at=NEW.updated_at,
      finished_at=NULL,delivered_at=NULL,acknowledged_at=NULL,abandoned_at=NULL,
      state_since=NEW.updated_at,deadline_at=NEW.deadline,next_action_at=NULL,
      episode=episode+1,escalation_level=0,last_error=NULL,revision=revision+1,
      subject_refs=json_remove(subject_refs,'$.answer_command','$.answer_destination')
      WHERE realm=NEW.realm AND kind='decision' AND idempotency_key=CAST(NEW.id AS TEXT)
        AND NEW.state IN ('open','snoozed') AND OLD.state NOT IN ('open','snoozed');
    UPDATE obligations SET
      outcome=CASE WHEN json_extract(NEW.answer,'$._effect_failed') THEN 'effect_failed'
        WHEN NEW.state='expired' AND json_extract(NEW.answer,'$.option') IS NOT NULL THEN 'default' ELSE NEW.state END,
      finished_at=coalesce(finished_at,NEW.updated_at),state_since=max(state_since,NEW.updated_at),
      state=CASE WHEN state='abandoned' THEN state
        WHEN (NEW.ref NOT LIKE 'session:%' OR NEW.answer IS NULL) AND NOT coalesce(json_extract(NEW.answer,'$._effect_failed'),0) THEN 'acknowledged'
        WHEN state IN ('delivered','acknowledged') THEN state ELSE 'finished' END,
      delivered_at=CASE WHEN (NEW.ref NOT LIKE 'session:%' OR NEW.answer IS NULL) AND NOT coalesce(json_extract(NEW.answer,'$._effect_failed'),0) THEN coalesce(delivered_at,NEW.updated_at) ELSE delivered_at END,
      acknowledged_at=CASE WHEN (NEW.ref NOT LIKE 'session:%' OR NEW.answer IS NULL) AND NOT coalesce(json_extract(NEW.answer,'$._effect_failed'),0) THEN coalesce(acknowledged_at,NEW.updated_at) ELSE acknowledged_at END,
      last_error=CASE WHEN json_extract(NEW.answer,'$._effect_failed') THEN 'decision_effect_unconfirmed' ELSE last_error END,
      deadline_at=NULL,next_action_at=NULL,revision=revision+1
      WHERE realm=NEW.realm AND kind='decision' AND idempotency_key=CAST(NEW.id AS TEXT)
        AND NEW.state NOT IN ('open','snoozed') AND state!='abandoned';
    INSERT OR IGNORE INTO obligation_events
      SELECT id,'card:'||NEW.updated_at||':'||NEW.state,state,NEW.updated_at,
        json_object('decision',NEW.id,'disposition',NEW.state,'version',NEW.updated_at)
      FROM obligations WHERE realm=NEW.realm AND kind='decision' AND idempotency_key=CAST(NEW.id AS TEXT);
END;

-- Earlier shadow rows did not follow card closure. Project only committed
-- dispositions; old expiry could have swallowed an effect failure, so never
-- manufacture a successful default or a destination receipt from it.
UPDATE obligations AS o SET
  outcome=CASE WHEN d.state='expired' AND d.answer IS NOT NULL THEN 'legacy_effect_unconfirmed' ELSE d.state END,
  finished_at=coalesce(o.finished_at,d.updated_at),state_since=max(o.state_since,d.updated_at),
  state=CASE WHEN (d.ref NOT LIKE 'session:%' OR d.answer IS NULL)
                  AND NOT(d.state='expired' AND d.answer IS NOT NULL) THEN 'acknowledged' ELSE 'finished' END,
  delivered_at=CASE WHEN (d.ref NOT LIKE 'session:%' OR d.answer IS NULL)
                  AND NOT(d.state='expired' AND d.answer IS NOT NULL) THEN coalesce(o.delivered_at,d.updated_at) ELSE o.delivered_at END,
  acknowledged_at=CASE WHEN (d.ref NOT LIKE 'session:%' OR d.answer IS NULL)
                  AND NOT(d.state='expired' AND d.answer IS NOT NULL) THEN coalesce(o.acknowledged_at,d.updated_at) ELSE o.acknowledged_at END,
  last_error=CASE WHEN d.state='expired' AND d.answer IS NOT NULL THEN 'legacy_decision_effect_unconfirmed' ELSE o.last_error END,
  deadline_at=NULL,next_action_at=NULL,revision=o.revision+1
FROM decisions d WHERE o.realm=d.realm AND o.kind='decision' AND o.idempotency_key=CAST(d.id AS TEXT)
  AND d.state NOT IN ('open','snoozed') AND o.state IN ('created','started');
INSERT OR IGNORE INTO obligation_events
  SELECT o.id,'card:legacy-closure',o.state,d.updated_at,json_object('decision',d.id,'disposition',d.state,'legacy',1)
  FROM obligations o JOIN decisions d ON d.realm=o.realm AND o.idempotency_key=CAST(d.id AS TEXT)
  WHERE o.kind='decision' AND d.state NOT IN ('open','snoozed') AND o.state NOT IN ('created','started','abandoned');
