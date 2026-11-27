-- Empire 5 — Migration 010: sector infrastructure (road / rail / defense)
--
-- Ported from: include/sect.h  sct_road / sct_rail / sct_defense
--   road    — road network quality 0-100%; cuts overland movement cost
--             (move.c: cost -= base * 0.009 * sct_road)
--   rail    — rail network quality 0-100%; required for train movement
--             (move.c: cost = base - base * 0.0099 * sct_rail)
--   defense — defense factor 0-100%; replaces efficiency as the sector's
--             defensive value when the defense-factor infrastructure is on
--             (sect.h SCT_DEFENSE)
--
-- These are the fields the `improve` command raises.  They default to 0,
-- matching a freshly generated world in the reference (fairland lays no
-- roads or rails), so existing games are unaffected by this migration.

ALTER TABLE sectors ADD COLUMN road    INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sectors ADD COLUMN rail    INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sectors ADD COLUMN defense INTEGER NOT NULL DEFAULT 0;

INSERT OR IGNORE INTO schema_version(version) VALUES (10);
