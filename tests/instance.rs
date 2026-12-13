//! One `pan:Instance` per store, written by the daemon at open (pan issue
//! #28): the Instance is whatever pand is running over, and its id is the
//! filepath to the instance — the storage root.

use std::path::{Path, PathBuf};

use pan::instance::InstanceFacts;
use pan::{Pan, QueryResults};

const ROOT: &str = "/mnt/media/_pan";
const ROOT_ID: &str = "%2Fmnt%2Fmedia%2F_pan";

fn facts(root: &str, port: u16) -> InstanceFacts {
    InstanceFacts {
        root: PathBuf::from(root),
        base_url: format!("http://127.0.0.1:{port}"),
        listen_port: port,
    }
}

fn instances(store: &Pan) -> Vec<String> {
    match store
        .query("SELECT ?s WHERE { ?s a pan:Instance }")
        .unwrap()
    {
        QueryResults::Solutions(sols) => sols
            .filter_map(|r| r.ok())
            .map(|r| r.get("s").unwrap().to_string())
            .collect(),
        _ => panic!("not a select"),
    }
}

fn fields(store: &Pan, iri: &str) -> Vec<(String, String)> {
    let q = format!("SELECT ?p ?o WHERE {{ <{iri}> ?p ?o }}");
    match store.query(&q).unwrap() {
        QueryResults::Solutions(sols) => sols
            .filter_map(|r| r.ok())
            .map(|r| {
                (
                    r.get("p").unwrap().to_string(),
                    r.get("o").unwrap().to_string(),
                )
            })
            .collect(),
        _ => panic!("not a select"),
    }
}

#[test]
fn a_store_carries_exactly_one_instance_with_the_declared_fields_spelled_pan() {
    let dir = tempfile::tempdir().unwrap();
    let store = Pan::open(dir.path()).unwrap();
    assert!(
        instances(&store).is_empty(),
        "a bare open writes no Instance"
    );

    store.declare_instance(&facts(ROOT, 7401), "default/test").unwrap();
    let iri = format!("https://subtexture.org/pan/Instance/{ROOT_ID}");
    assert_eq!(instances(&store), vec![format!("<{iri}>")]);

    let f = fields(&store, &iri);
    let pan = "https://subtexture.org/ontology/pan/";
    let get = |local: &str| -> Vec<String> {
        f.iter()
            .filter(|(p, _)| p == &format!("<{pan}{local}>"))
            .map(|(_, o)| o.clone())
            .collect()
    };
    assert_eq!(
        get("id"),
        vec![format!("<{iri}>")],
        "pan:id is the node itself"
    );
    assert_eq!(get("createdDate").len(), 1);
    assert_eq!(
        get("fsRoot"),
        vec![format!("\"{ROOT}\"")],
        "fsRoot is the instance's root in the clear, not this store's media root"
    );
    assert_eq!(get("instanceMode"), vec!["\"managed\""]);
    assert_eq!(get("sourceFormat"), vec!["\"image/png\""]);
    assert_eq!(
        get("listenPort"),
        vec!["\"7401\"^^<http://www.w3.org/2001/XMLSchema#integer>"]
    );
    assert_eq!(
        get("primaryGraph"),
        vec!["\"http://127.0.0.1:7401/pan/default/test/sparql\"".to_string()]
    );
    assert!(get("localGraph").is_empty(), "pand keeps no cache graph");
    for (p, _) in &f {
        assert!(
            p.contains("/ontology/pan/") || p.contains("rdf-syntax-ns#type"),
            "every Instance predicate is pan: — got {p}"
        );
    }
}

#[test]
fn two_stores_of_one_daemon_carry_the_same_instance_id() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let sa = Pan::open(a.path()).unwrap();
    let sb = Pan::open(b.path()).unwrap();
    let f = facts(ROOT, 7401);
    sa.declare_instance(&f, "default/test").unwrap();
    sb.declare_instance(&f, "default/test").unwrap();
    assert_eq!(instances(&sa), instances(&sb));
    assert_eq!(
        instances(&sa),
        vec![format!("<https://subtexture.org/pan/Instance/{ROOT_ID}>")]
    );
}

#[test]
fn a_second_open_leaves_exactly_one_instance_and_keeps_its_creation_date() {
    let dir = tempfile::tempdir().unwrap();
    let iri = format!("https://subtexture.org/pan/Instance/{ROOT_ID}");
    let created = {
        let store = Pan::open(dir.path()).unwrap();
        store.declare_instance(&facts(ROOT, 7401), "default/test").unwrap();
        fields(&store, &iri)
            .into_iter()
            .find(|(p, _)| p.ends_with("/createdDate>"))
            .map(|(_, o)| o)
            .unwrap()
    };
    let store = Pan::open(dir.path()).unwrap();
    // Same root, the port moved: the record is rewritten, not doubled.
    store.declare_instance(&facts(ROOT, 7402), "default/test").unwrap();
    assert_eq!(instances(&store).len(), 1);
    let f = fields(&store, &iri);
    assert!(f
        .iter()
        .any(|(p, o)| p.ends_with("/listenPort>") && o.starts_with("\"7402\"")));
    assert!(f
        .iter()
        .any(|(p, o)| p.ends_with("/createdDate>") && o == &created));
    // The root moved: the old node goes, still exactly one, and a path with
    // a space and a non-ASCII byte is carried whole.
    let moved = Path::new("/Volumes/my disk/pän");
    store
        .declare_instance(&facts(moved.to_str().unwrap(), 7402), "default/test")
        .unwrap();
    assert_eq!(
        instances(&store),
        vec!["<https://subtexture.org/pan/Instance/%2FVolumes%2Fmy%20disk%2Fp%C3%A4n>"]
    );
}
