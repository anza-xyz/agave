use std::sync::atomic::{AtomicU64, Ordering};

/// What one pass of the prefetch thread did, accumulated once per pass
#[derive(Debug, Default)]
pub struct PrefetchAccountsStatsSub {
    pub num_received: u64,
    pub num_skipped_cached: u64,
    pub num_skipped_outstanding: u64,
    pub num_not_in_index: u64,
    pub num_issued: u64,
    pub num_stored: u64,
    pub num_already_cached: u64,
    pub num_page_cache_reads: u64,
    pub num_disk_reads: u64,
    pub num_data_reads: u64,
    pub num_past_end: u64,
    pub num_dropped_io_uring_queue_full: u64,
    pub read_us: u64,
    pub max_read_us: u64,
    pub max_in_flight: usize,
}

#[derive(Debug, Default)]
pub struct PrefetchAccountsStats {
    /// pubkeys dropped because the prefetch thread's queue was full
    pub num_dropped: AtomicU64,
    /// pubkeys dropped because there is no prefetch thread
    pub num_disconnected: AtomicU64,
    /// pubkeys the prefetch thread took from its queue
    pub num_received: AtomicU64,
    /// pubkeys dropped because a cache already held them
    pub num_skipped_cached: AtomicU64,
    /// pubkeys dropped because an earlier prefetch was still loading them
    pub num_skipped_outstanding: AtomicU64,
    /// pubkeys with no rooted version in the index
    pub num_not_in_index: AtomicU64,
    /// reads issued to storage
    pub num_issued: AtomicU64,
    /// accounts stored in the read cache
    pub num_stored: AtomicU64,
    /// accounts not stored because a critical path load had already cached them
    pub num_already_cached: AtomicU64,
    /// meta entry reads fast enough to have been served from the page cache
    pub num_page_cache_reads: AtomicU64,
    /// meta entry reads slow enough to have gone to disk
    pub num_disk_reads: AtomicU64,
    /// data entry reads for accounts whose meta entry did not hold all their data
    pub num_data_reads: AtomicU64,
    /// accounts not read because the index put them at or past the end of their file
    pub num_past_end: AtomicU64,
    /// accounts not read because the reader already had the maximum number of reads in flight
    pub num_dropped_io_uring_queue_full: AtomicU64,
    /// total time from pushing each read to its completion
    pub read_us: AtomicU64,
    /// the slowest read
    pub max_read_us: AtomicU64,
    /// the most reads in flight at once
    pub max_in_flight: AtomicU64,
}

impl PrefetchAccountsStats {
    pub fn accumulate_sub_stats(&self, pass_stats: PrefetchAccountsStatsSub) {
        self.num_received
            .fetch_add(pass_stats.num_received, Ordering::Relaxed);
        self.num_skipped_cached
            .fetch_add(pass_stats.num_skipped_cached, Ordering::Relaxed);
        self.num_skipped_outstanding
            .fetch_add(pass_stats.num_skipped_outstanding, Ordering::Relaxed);
        self.num_not_in_index
            .fetch_add(pass_stats.num_not_in_index, Ordering::Relaxed);
        self.num_issued
            .fetch_add(pass_stats.num_issued, Ordering::Relaxed);
        self.num_stored
            .fetch_add(pass_stats.num_stored, Ordering::Relaxed);
        self.num_already_cached
            .fetch_add(pass_stats.num_already_cached, Ordering::Relaxed);
        self.num_page_cache_reads
            .fetch_add(pass_stats.num_page_cache_reads, Ordering::Relaxed);
        self.num_disk_reads
            .fetch_add(pass_stats.num_disk_reads, Ordering::Relaxed);
        self.num_data_reads
            .fetch_add(pass_stats.num_data_reads, Ordering::Relaxed);
        self.num_past_end
            .fetch_add(pass_stats.num_past_end, Ordering::Relaxed);
        self.num_dropped_io_uring_queue_full.fetch_add(
            pass_stats.num_dropped_io_uring_queue_full,
            Ordering::Relaxed,
        );
        self.read_us
            .fetch_add(pass_stats.read_us, Ordering::Relaxed);
        self.max_read_us
            .fetch_max(pass_stats.max_read_us, Ordering::Relaxed);
        self.max_in_flight
            .fetch_max(pass_stats.max_in_flight as u64, Ordering::Relaxed);
    }

    pub fn report(&self) {
        datapoint_info!(
            "accounts_db_prefetch_accounts",
            (
                "num_dropped",
                self.num_dropped.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "num_disconnected",
                self.num_disconnected.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "num_received",
                self.num_received.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "num_skipped_cached",
                self.num_skipped_cached.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "num_skipped_outstanding",
                self.num_skipped_outstanding.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "num_not_in_index",
                self.num_not_in_index.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "num_issued",
                self.num_issued.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "num_stored",
                self.num_stored.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "num_already_cached",
                self.num_already_cached.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "num_page_cache_reads",
                self.num_page_cache_reads.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "num_disk_reads",
                self.num_disk_reads.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "num_data_reads",
                self.num_data_reads.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "num_past_end",
                self.num_past_end.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "num_dropped_io_uring_queue_full",
                self.num_dropped_io_uring_queue_full
                    .swap(0, Ordering::Relaxed),
                i64
            ),
            ("read_us", self.read_us.swap(0, Ordering::Relaxed), i64),
            (
                "max_read_us",
                self.max_read_us.swap(0, Ordering::Relaxed),
                i64
            ),
            (
                "max_in_flight",
                self.max_in_flight.swap(0, Ordering::Relaxed),
                i64
            ),
        );
    }
}
