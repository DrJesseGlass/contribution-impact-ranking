//! Every shipped target config must parse. Checking patterns against the
//! target's tree needs a clone, so that is left to `check-config`.

use std::path::Path;

use contribution_impact_ranking::config::Config;

#[test]
fn every_target_config_parses() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("targets");
    let mut count = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "toml") {
            Config::load(&path).unwrap_or_else(|err| panic!("{err:?}"));
            count += 1;
        }
    }
    assert!(count > 0, "no target configs found in {}", dir.display());
}
