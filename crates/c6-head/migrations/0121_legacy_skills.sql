-- The head needs the normal skill and memory writers. Leave the sources
-- intact until it commits cleanup and completion together at startup.
INSERT INTO settings(key,value) VALUES ('legacy_skills_v1','pending');
