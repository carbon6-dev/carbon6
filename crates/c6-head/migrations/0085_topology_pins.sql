-- An empty topology_json explicitly opts out of an inherited pin.
CREATE TABLE session_topology_pins (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    topology_json TEXT NOT NULL
);
