//! Opt-in operator example. See CONTRIBUTING.md for a synthetic walk-through.
use clap::{Args, Parser};
use serde_json::json;
use telex::application_client::{
    observer::{Direction, MessagePage, StoreObserver},
    LogicalStoreId,
};

/// Search one authorized store, then follow a hit by thread ID.
#[derive(Parser)]
struct Options {
    /// Explicit named backend profile (no implicit default).
    #[arg(long)]
    backend: String,
    /// Expected logical store ID from the operator's trusted configuration.
    #[arg(long)]
    store: String,
    #[command(flatten)]
    query: Query,
    /// Exclusive message ID. For search, use next_before even after zero hits.
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    before: Option<i64>,
    /// Messages examined per search page, or summaries per thread page.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(i64).range(1..=100))]
    limit: i64,
}

#[derive(Args)]
#[group(required = true, multiple = false)]
struct Query {
    /// Literal, case-sensitive substring of the full subject.
    #[arg(long)]
    subject: Option<String>,
    /// Follow a hit with the existing Explorer thread read, newest first.
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    thread: Option<i64>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Options::parse();
    let observer =
        StoreObserver::connect(Some(&args.backend), None, &LogicalStoreId(args.store)).await?;
    let page = if let Some(subject) = args.query.subject {
        serde_json::to_value(
            observer
                .search_subject(&subject, args.before, args.limit)
                .await?,
        )?
    } else {
        let messages = observer
            .messages(MessagePage {
                direction: Direction::Older,
                cursor: args.before,
                address_filter: None,
                recipient: None,
                thread_id: args.query.thread,
                limit: args.limit,
            })
            .await?;
        let next = (messages.len() == args.limit as usize).then(|| messages.last().unwrap().id);
        json!({ "messages": messages, "next_before": next })
    };
    println!("{page}");
    Ok(())
}
