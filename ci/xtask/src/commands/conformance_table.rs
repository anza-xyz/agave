use {
    crate::github::{self, Repo},
    anyhow::{Context, Result, bail},
    cargo_metadata::{DependencyKind, Metadata, MetadataCommand, PackageId},
    clap::Args,
    log::info,
    serde::Serialize,
    std::{
        cmp::Reverse,
        collections::{HashMap, HashSet},
        path::{Path, PathBuf},
    },
};

#[derive(Args)]
#[group(required = true, multiple = false)]
pub struct CommandArgs {
    /// The pull request number to inspect for changed files.
    #[arg(long)]
    pub pr_number: Option<u64>,
    /// Select every fixture set.
    #[arg(long)]
    pub all: bool,
}

/// One row of the conformance dispatch table.
#[derive(Serialize)]
pub struct TableEntry {
    pub fixtures_dir: String,
    pub package: String,
    pub bin: String,
}

const AGAVE: &str = "agave-conformance";
const SVM: &str = "solana-svm-conformance";

/// A fixture set and the `dev-bins` harness that runs it.
struct FixtureSet {
    fixtures_dir: &'static str,
    package: &'static str,
    bin: &'static str,
    anchors: &'static [&'static str],
}

impl FixtureSet {
    fn entry(&self) -> TableEntry {
        TableEntry {
            fixtures_dir: self.fixtures_dir.to_string(),
            package: self.package.to_string(),
            bin: self.bin.to_string(),
        }
    }
}

const FIXTURE_SETS: &[FixtureSet] = &[
    FixtureSet {
        fixtures_dir: "instr",
        package: SVM,
        bin: "test_exec_instr",
        anchors: &["solana-svm"],
    },
    FixtureSet {
        fixtures_dir: "txn",
        package: AGAVE,
        bin: "test_exec_txn",
        anchors: &[
            "agave-feature-set",
            "solana-accounts-db",
            "solana-runtime",
            "solana-runtime-transaction",
            "solana-svm",
            "solana-svm-timings",
        ],
    },
    FixtureSet {
        fixtures_dir: "block",
        package: AGAVE,
        bin: "test_exec_block",
        anchors: &[
            "agave-feature-set",
            "solana-accounts-db",
            "solana-cost-model",
            "solana-lattice-hash",
            "solana-leader-schedule",
            "solana-runtime",
            "solana-runtime-transaction",
            "solana-svm",
            "solana-svm-timings",
            "solana-vote",
        ],
    },
    FixtureSet {
        fixtures_dir: "elf_loader",
        package: SVM,
        bin: "test_exec_elf_loader",
        anchors: &[
            "solana-compute-budget",
            "solana-program-runtime",
            "solana-svm",
            "solana-syscalls",
        ],
    },
    FixtureSet {
        fixtures_dir: "syscall",
        package: SVM,
        bin: "test_exec_vm_syscall",
        anchors: &["solana-program-runtime", "solana-svm"],
    },
    FixtureSet {
        fixtures_dir: "vm_serialization",
        package: SVM,
        bin: "test_exec_vm_serialization",
        anchors: &["solana-program-runtime", "solana-svm"],
    },
    FixtureSet {
        fixtures_dir: "cost",
        package: AGAVE,
        bin: "test_exec_cost",
        anchors: &[
            "solana-cost-model",
            "solana-runtime-transaction",
            "solana-svm",
        ],
    },
    FixtureSet {
        fixtures_dir: "shred",
        package: AGAVE,
        bin: "test_exec_shred",
        anchors: &[
            "agave-feature-set",
            "agave-shred-wire-format",
            "solana-accounts-db",
            "solana-ledger",
            "solana-runtime",
            "solana-runtime-transaction",
            "solana-svm",
        ],
    },
    FixtureSet {
        fixtures_dir: "gossip",
        package: AGAVE,
        bin: "test_exec_gossip",
        anchors: &["solana-bloom", "solana-gossip"],
    },
];

fn repo_root() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    root.canonicalize().unwrap_or(root)
}

/// The resolved dependency graph of the `dev-bins` workspace the harnesses
/// are built from, so it holds the feature-gated edges they enable.
struct BuildGraph {
    /// Repo-relative directory and name of each local package.
    local_dirs: Vec<(PathBuf, String)>,
    /// Names of local packages by id.
    local_names: HashMap<PackageId, String>,
    /// Normal and build dependencies of every package.
    deps: HashMap<PackageId, Vec<PackageId>>,
}

impl BuildGraph {
    fn new(
        local: impl IntoIterator<Item = (PackageId, String, PathBuf)>,
        deps: HashMap<PackageId, Vec<PackageId>>,
    ) -> Self {
        let mut local_dirs = Vec::new();
        let mut local_names = HashMap::new();
        for (id, name, dir) in local {
            local_dirs.push((dir, name.clone()));
            local_names.insert(id, name);
        }
        local_dirs.sort_by_key(|(dir, _)| Reverse(dir.as_os_str().len()));
        Self {
            local_dirs,
            local_names,
            deps,
        }
    }

    fn load() -> Result<Self> {
        let metadata = MetadataCommand::new()
            .manifest_path(repo_root().join("dev-bins/Cargo.toml"))
            .exec()?;
        Self::from_metadata(metadata)
    }

    fn from_metadata(metadata: Metadata) -> Result<Self> {
        let repo_root = metadata
            .workspace_root
            .parent()
            .context("`dev-bins` workspace root has no parent")?;
        let local = metadata
            .packages
            .into_iter()
            .filter(|package| package.source.is_none())
            .filter_map(|package| {
                let dir = package
                    .manifest_path
                    .parent()?
                    .strip_prefix(repo_root)
                    .ok()?
                    .into();
                Some((package.id, package.name.to_string(), dir))
            });
        let deps = metadata
            .resolve
            .context("`cargo metadata` returned no dependency graph")?
            .nodes
            .into_iter()
            .map(|node| {
                let deps = node
                    .deps
                    .into_iter()
                    .filter(|dep| {
                        dep.dep_kinds.iter().any(|info| {
                            matches!(info.kind, DependencyKind::Normal | DependencyKind::Build)
                        })
                    })
                    .map(|dep| dep.pkg)
                    .collect();
                (node.id, deps)
            })
            .collect();
        Ok(Self::new(local, deps))
    }

    fn packages_for_files(&self, files: &[String]) -> HashSet<String> {
        files
            .iter()
            .filter_map(|file| {
                self.local_dirs
                    .iter()
                    .find(|(dir, _)| Path::new(file).starts_with(dir))
                    .map(|(_, name)| name.clone())
            })
            .collect()
    }

    fn local_closure(&self, anchors: &[&str]) -> Result<HashSet<String>> {
        let mut stack = Vec::new();
        for anchor in anchors {
            let len = stack.len();
            stack.extend(
                self.local_names
                    .iter()
                    .filter(|(_, name)| name == anchor)
                    .map(|(id, _)| id),
            );
            if stack.len() == len {
                bail!("anchor `{anchor}` is not a local package of the `dev-bins` build graph");
            }
        }

        let mut seen = HashSet::new();
        while let Some(id) = stack.pop() {
            if seen.insert(id) {
                stack.extend(self.deps.get(id).into_iter().flatten());
            }
        }
        Ok(seen
            .into_iter()
            .filter_map(|id| self.local_names.get(id).cloned())
            .collect())
    }
}

fn select_entries(
    fixture_sets: &[FixtureSet],
    changed_packages: &HashSet<String>,
    graph: &BuildGraph,
) -> Result<Vec<TableEntry>> {
    let mut entries = Vec::new();
    for set in fixture_sets {
        let closure = graph.local_closure(set.anchors)?;
        if changed_packages.contains(set.package) || !closure.is_disjoint(changed_packages) {
            info!(
                "selected: {} (harness={}/{})",
                set.fixtures_dir, set.package, set.bin
            );
            entries.push(set.entry());
        }
    }
    Ok(entries)
}

fn all_entries() -> Vec<TableEntry> {
    FIXTURE_SETS.iter().map(FixtureSet::entry).collect()
}

const WORKSPACE_WIDE: &[&str] = &[
    "Cargo.lock",
    "Cargo.toml",
    "dev-bins/Cargo.lock",
    "dev-bins/Cargo.toml",
];

fn is_workspace_wide_change(changed_files: &[String]) -> bool {
    changed_files
        .iter()
        .any(|f| WORKSPACE_WIDE.contains(&f.as_str()))
}

const CONFORMANCE_INFRA: &[&str] = &[
    ".github/workflows/conformance-dispatch.yml",
    "ci/build-conformance.sh",
    "ci/download-test-vectors.sh",
    "ci/test-conformance.sh",
    "ci/xtask/src/commands/conformance_table.rs",
];

fn is_infra_change(changed_files: &[String]) -> bool {
    changed_files
        .iter()
        .any(|f| CONFORMANCE_INFRA.contains(&f.as_str()))
}

pub async fn run(args: CommandArgs) -> Result<()> {
    let Some(pr_number) = args.pr_number else {
        println!("{}", serde_json::to_string(&all_entries())?);
        return Ok(());
    };
    let repo = Repo::from_env();
    let changed_files = github::get_changed_files(&repo, pr_number).await?;

    if changed_files.is_empty() {
        println!("[]");
        return Ok(());
    }

    let entries = if is_workspace_wide_change(&changed_files) {
        info!("workspace manifest/lockfile changed; dispatching all fixture sets");
        all_entries()
    } else if is_infra_change(&changed_files) {
        info!("conformance CI infrastructure changed; dispatching all fixture sets");
        all_entries()
    } else {
        let graph = BuildGraph::load()?;
        let changed_packages = graph.packages_for_files(&changed_files);
        info!("changed packages: {changed_packages:?}");
        select_entries(FIXTURE_SETS, &changed_packages, &graph)?
    };

    println!("{}", serde_json::to_string(&entries)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use {super::*, pretty_assertions::assert_eq, regex::Regex, std::fs};

    fn id(name: &str) -> PackageId {
        PackageId {
            repr: name.to_string(),
        }
    }

    /// Builds a graph from local packages, given as (name, repo-relative dir),
    /// and (from, to) dependency edges between any packages.
    fn build_graph(local: &[(&str, &str)], edges: &[(&str, &str)]) -> BuildGraph {
        let local = local
            .iter()
            .map(|&(name, dir)| (id(name), name.to_string(), dir.into()));
        let mut deps: HashMap<PackageId, Vec<PackageId>> = HashMap::new();
        for &(from, to) in edges {
            deps.entry(id(from)).or_default().push(id(to));
        }
        BuildGraph::new(local, deps)
    }

    /// A graph holding every harness package and anchor of `FIXTURE_SETS` as
    /// a leaf, plus `edges` between them.
    fn fixture_sets_graph(edges: &[(&str, &str)]) -> BuildGraph {
        let names: HashSet<&str> = FIXTURE_SETS
            .iter()
            .flat_map(|set| set.anchors.iter().copied().chain([set.package]))
            .chain(edges.iter().flat_map(|&(from, to)| [from, to]))
            .collect();
        let local: Vec<(&str, &str)> = names.into_iter().map(|name| (name, name)).collect();
        build_graph(&local, edges)
    }

    fn fixture_dirs(entries: &[TableEntry]) -> Vec<&str> {
        entries.iter().map(|e| e.fixtures_dir.as_str()).collect()
    }

    fn select(graph: &BuildGraph, changed: &[&str]) -> Vec<TableEntry> {
        let changed = changed.iter().map(|s| s.to_string()).collect();
        select_entries(FIXTURE_SETS, &changed, graph).unwrap()
    }

    #[test]
    fn test_packages_for_files() {
        let graph = build_graph(
            &[
                ("solana-svm", "svm"),
                (SVM, "svm-conformance"),
                ("solana-accounts-db", "accounts-db"),
                ("agave-store-histogram", "accounts-db/store-histogram"),
            ],
            &[],
        );
        let files = |files: &[&str]| {
            let files: Vec<String> = files.iter().map(|s| s.to_string()).collect();
            let mut packages: Vec<String> = graph.packages_for_files(&files).into_iter().collect();
            packages.sort();
            packages
        };

        assert_eq!(files(&["svm/src/lib.rs"]), vec!["solana-svm"]);
        assert_eq!(files(&["svm-conformance/src/syscall.rs"]), vec![SVM]);
        assert_eq!(
            files(&["accounts-db/store-histogram/src/main.rs"]),
            vec!["agave-store-histogram"]
        );
        assert_eq!(
            files(&["accounts-db/Cargo.toml"]),
            vec!["solana-accounts-db"]
        );
        assert!(files(&["README.md", "core/src/lib.rs", "svm.md"]).is_empty());
    }

    #[test]
    fn test_local_closure_follows_deps_through_external_packages() {
        // `ext` is not local, like a patched registry crate.
        let graph = build_graph(
            &[
                ("a", "a"),
                ("b", "b"),
                ("c", "c"),
                ("unrelated", "unrelated"),
            ],
            &[("a", "b"), ("b", "ext"), ("ext", "c")],
        );
        let closure = graph.local_closure(&["a"]).unwrap();
        assert_eq!(closure, ["a", "b", "c"].map(str::to_string).into());
    }

    #[test]
    fn test_local_closure_rejects_unknown_anchor() {
        let graph = build_graph(&[("a", "a")], &[("a", "ext")]);
        assert!(graph.local_closure(&["a", "missing"]).is_err());
        assert!(graph.local_closure(&["ext"]).is_err());
    }

    #[test]
    fn test_no_changes_selects_nothing() {
        let graph = fixture_sets_graph(&[]);
        assert!(select(&graph, &[]).is_empty());
        assert!(select(&graph, &["unrelated"]).is_empty());
    }

    #[test]
    fn test_transitive_dep_selects_fixtures() {
        // `solana-syscalls` sits behind `solana-svm`'s `conformance` feature
        // and is a dependent, not a dependency, of `solana-program-runtime`.
        let graph = fixture_sets_graph(&[
            ("solana-svm", "solana-syscalls"),
            ("solana-svm", "solana-program-runtime"),
            ("solana-syscalls", "solana-program-runtime"),
            ("solana-gossip", "solana-bloom"),
        ]);
        assert_eq!(
            fixture_dirs(&select(&graph, &["solana-syscalls"])),
            vec![
                "instr",
                "txn",
                "block",
                "elf_loader",
                "syscall",
                "vm_serialization",
                "cost",
                "shred",
            ]
        );
        assert_eq!(
            fixture_dirs(&select(&graph, &["solana-bloom"])),
            vec!["gossip"]
        );
    }

    #[test]
    fn test_anchor_selects_fixtures() {
        let graph = fixture_sets_graph(&[]);
        assert_eq!(
            fixture_dirs(&select(&graph, &["solana-cost-model"])),
            vec!["block", "cost"]
        );
        assert_eq!(
            fixture_dirs(&select(&graph, &["solana-syscalls"])),
            vec!["elf_loader"]
        );
    }

    #[test]
    fn test_harness_changes_select_harness_fixtures() {
        let graph = fixture_sets_graph(&[]);
        assert_eq!(
            fixture_dirs(&select(&graph, &[AGAVE])),
            vec!["txn", "block", "cost", "shred", "gossip"]
        );
        assert_eq!(
            fixture_dirs(&select(&graph, &[SVM])),
            vec!["instr", "elf_loader", "syscall", "vm_serialization"]
        );
    }

    #[test]
    fn test_unknown_anchor_fails_selection() {
        let graph = build_graph(&[("solana-svm", "svm")], &[]);
        let changed = ["solana-svm".to_string()].into();
        assert!(select_entries(FIXTURE_SETS, &changed, &graph).is_err());
    }

    #[test]
    fn test_entry_json_shape() {
        let json = serde_json::to_string(&FIXTURE_SETS[0].entry()).unwrap();
        assert_eq!(
            json,
            r#"{"fixtures_dir":"instr","package":"solana-svm-conformance","bin":"test_exec_instr"}"#
        );
    }

    #[test]
    fn test_all_entries_covers_every_fixture() {
        assert_eq!(all_entries().len(), FIXTURE_SETS.len());
    }

    /// The harness module each fixture set runs, relative to the repo root.
    const HARNESS_MODULES: &[(&str, &str)] = &[
        ("instr", "svm-conformance/src/instr.rs"),
        ("txn", "conformance/src/txn.rs"),
        ("block", "conformance/src/block.rs"),
        ("elf_loader", "svm-conformance/src/elf_loader.rs"),
        ("syscall", "svm-conformance/src/syscall.rs"),
        ("vm_serialization", "svm-conformance/src/serialization.rs"),
        ("cost", "conformance/src/cost.rs"),
        ("shred", "conformance/src/shred.rs"),
        ("gossip", "conformance/src/gossip.rs"),
    ];

    /// The local crates a harness module and the sibling modules it reaches
    /// through `crate::` use outside their tests, which sit after
    /// `#[cfg(test)]` at the end of each module.
    fn harness_imports(module: &Path, local_crates: &HashSet<String>) -> Vec<String> {
        let crate_ref = Regex::new(r"\b(?:solana|agave)_[a-z0-9_]+\b").unwrap();
        let module_ref = Regex::new(r"\bcrate::([a-z0-9_]+)").unwrap();
        let src_dir = module.parent().unwrap();

        let mut imports = HashSet::new();
        let mut visited = HashSet::new();
        let mut stack = vec![module.to_path_buf()];
        while let Some(path) = stack.pop() {
            if !visited.insert(path.clone()) {
                continue;
            }
            let source = fs::read_to_string(&path).unwrap();
            let source = source.split("#[cfg(test)]").next().unwrap();
            imports.extend(
                crate_ref
                    .find_iter(source)
                    .map(|m| m.as_str().replace('_', "-"))
                    .filter(|name| local_crates.contains(name)),
            );
            stack.extend(
                module_ref
                    .captures_iter(source)
                    .map(|c| src_dir.join(format!("{}.rs", &c[1]))),
            );
        }
        let mut imports: Vec<String> = imports.into_iter().collect();
        imports.sort();
        imports
    }

    #[test]
    fn test_fixture_set_anchors_match_harness_imports() {
        let root = repo_root();
        let manifest: toml::Table = fs::read_to_string(root.join("dev-bins/Cargo.toml"))
            .unwrap()
            .parse()
            .unwrap();
        let local_crates: HashSet<String> = manifest["workspace"]["dependencies"]
            .as_table()
            .unwrap()
            .iter()
            .filter(|(_, dep)| dep.get("path").is_some())
            .map(|(name, _)| name.clone())
            .collect();

        for set in FIXTURE_SETS {
            let (_, module) = HARNESS_MODULES
                .iter()
                .find(|(dir, _)| *dir == set.fixtures_dir)
                .unwrap();
            let mut anchors = set.anchors.to_vec();
            anchors.sort();
            assert_eq!(
                (set.fixtures_dir, anchors),
                (
                    set.fixtures_dir,
                    harness_imports(&root.join(module), &local_crates)
                        .iter()
                        .map(String::as_str)
                        .collect()
                )
            );
        }
    }

    #[cfg_attr(
        not(feature = "integration-tests"),
        ignore = "requires `cargo metadata` on dev-bins"
    )]
    #[test]
    fn test_dev_bins_graph_selects_syscall_fixtures() {
        let graph = BuildGraph::load().unwrap();
        let changed = graph.packages_for_files(&["syscalls/src/lib.rs".to_string()]);
        assert_eq!(changed, ["solana-syscalls".to_string()].into());
        let entries = select_entries(FIXTURE_SETS, &changed, &graph).unwrap();
        let dirs = fixture_dirs(&entries);
        for dir in ["instr", "elf_loader", "syscall", "vm_serialization"] {
            assert!(dirs.contains(&dir));
        }
        assert!(!dirs.contains(&"gossip"));
    }

    #[test]
    fn test_workspace_manifests_and_lockfiles_are_workspace_wide() {
        for &file in WORKSPACE_WIDE {
            assert!(is_workspace_wide_change(&[file.to_string()]));
        }
    }

    #[test]
    fn test_nested_manifest_is_not_workspace_wide() {
        assert!(!is_workspace_wide_change(&[
            "svm/Cargo.toml".to_string(),
            "programs/sbf/Cargo.lock".to_string(),
        ]));
    }

    #[test]
    fn test_infra_files_are_infra_changes() {
        for &file in CONFORMANCE_INFRA {
            assert!(is_infra_change(&[
                "README.md".to_string(),
                file.to_string()
            ]));
        }
    }

    #[test]
    fn test_other_ci_files_are_not_infra_changes() {
        assert!(!is_infra_change(&[
            ".github/workflows/ci.yml".to_string(),
            "ci/test-stable.sh".to_string(),
            "ci/xtask/src/commands/mod.rs".to_string(),
        ]));
    }
}
