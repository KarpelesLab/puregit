//! Run with `cargo bench --bench lookups`. Setup is outside the timed
//! sections. Verify results on each iteration before reporting a median.
use puregit::{
    Repository,
    config::Config,
    object::ObjectType,
    oid::HashAlgo,
    refs::{Expected, RefChange, RefEdit, Reference},
};
use std::{hint::black_box, time::Instant};

fn measure(label: &str, run: impl Fn()) {
    run();
    let mut samples = [0.0; 5];
    for sample in &mut samples {
        let start = Instant::now();
        run();
        *sample = start.elapsed().as_secs_f64() * 1000.0;
    }
    samples.sort_by(f64::total_cmp);
    println!("- {label} took {:.2} ms (median of five runs)", samples[2]);
}

fn main() {
    let mut config = Config::new();
    for i in 0..128 {
        config.add("remote", Some(&format!("origin{i}")), "url", "repo");
    }
    measure("One million configuration reads", || {
        for _ in 0..500_000 {
            assert_eq!(
                black_box(config.get("REMOTE", Some("origin127"), "url")),
                Some("repo")
            );
            assert!(black_box(config.get("core", None, "ignorecase")).is_none());
        }
    });
    for i in 128..15_000 {
        config.add("remote", Some(&format!("origin{i}")), "url", "repo");
    }
    measure("Listing 15,000 remote names", || {
        assert_eq!(black_box(config.subsections("remote")).len(), 15_000);
    });

    let root = std::env::temp_dir().join(format!("puregit-lookup-bench-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let repo = Repository::init_with_refs(&root, None, HashAlgo::Sha1, true).unwrap();
    let id = repo.write_object(ObjectType::Blob, b"benchmark").unwrap();
    let refs = repo.refs();
    let edits: Vec<_> = (0..1501)
        .map(|n| RefEdit {
            name: format!("refs/tags/tag{n:04}"),
            expected: Expected::Missing,
            change: RefChange::Set(Reference::Direct(id)),
        })
        .collect();
    refs.prepare(&edits).unwrap().commit().unwrap();
    refs.pack_refs(repo.objects(), true, true).unwrap();
    refs.update("refs/tags/latest", &Reference::Direct(id))
        .unwrap();
    measure("Resolving 2,000 refs through two reftables", || {
        for i in 0..2000 {
            let name = &edits[(i * 37) % edits.len()].name;
            assert_eq!(black_box(refs.resolve(name)).unwrap(), id);
        }
    });
    for edit in &edits {
        repo.write_reflog_only(
            &edit.name,
            &puregit::oid::ObjectId::zero(repo.algo()),
            &id,
            "created",
        );
    }
    refs.pack_refs(repo.objects(), true, true).unwrap();
    measure("Reading 100 reflogs in a table with 1,501 logs", || {
        for i in 0..100 {
            let name = &edits[(i * 37) % edits.len()].name;
            assert!(
                black_box(refs.table_log(name))
                    .unwrap()
                    .unwrap()
                    .ends_with(b"created\n")
            );
        }
    });
    drop(repo);
    std::fs::remove_dir_all(root).unwrap();
}
