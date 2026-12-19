-- Rust imports the versioned rows before retiring any of the source tables.
INSERT INTO settings(key,value) VALUES('upgrade.0117.rules','pending');
