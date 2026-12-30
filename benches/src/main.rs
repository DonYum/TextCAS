mod core_bench;
mod gc;
mod operations;
mod storage;

use textcas_store::{FsStore, PostgresStore, SqliteStore};

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let mode = args[1].as_str();
    if matches!(mode, "core" | "cross") {
        return core_bench::run(mode, &args[2], &args[3]);
    }
    // A failed worker must abort the barrier group immediately.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        hook(info);
        std::process::exit(1)
    }));
    let tmp = tempfile::tempdir().unwrap();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(8)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            match args[2].as_str() {
                "memory" if mode == "ops" => {
                    operations::run(textcas_store::InMemoryStore::new(), &args).await
                }
                "memory" => storage::run(textcas_store::InMemoryStore::new(), mode).await,
                "fs" if mode == "ops" => {
                    operations::run(FsStore::open(tmp.path()).unwrap(), &args).await
                }
                "sqlite" if mode == "ops" => {
                    operations::run(
                        SqliteStore::open(tmp.path().join("data.db")).unwrap(),
                        &args,
                    )
                    .await
                }
                "fs" => storage::run(FsStore::open(tmp.path()).unwrap(), mode).await,
                "sqlite" => {
                    storage::run(SqliteStore::open(tmp.path().join("data.db")).unwrap(), mode).await
                }
                "pg" => {
                    let port = std::env::var("BENCH_PG_PORT")
                        .unwrap()
                        .parse::<u16>()
                        .unwrap();
                    let url = format!("postgres://bench@127.0.0.1:{port}/postgres");
                    let pg = PostgresStore::connect(&url).await.unwrap();
                    if mode == "ops" {
                        operations::run(pg, &args).await;
                    } else if matches!(mode, "seed" | "sweep" | "verify") {
                        gc::run(pg, mode, args[3].parse().unwrap()).await;
                    } else {
                        storage::run(pg, mode).await
                    }
                }
                _ => panic!("unknown backend"),
            }
        });
}
