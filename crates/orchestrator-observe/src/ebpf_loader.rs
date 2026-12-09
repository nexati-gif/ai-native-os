//! eBPF program loader using aya

use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
use aya::{Ebpf, EbpfLoader, maps::RingBuf, programs::{TracePoint, Xdp, KProbe, KRetProbe}};
use aya::maps::MapData;
use orchestrator_common::{Error, Result, EventBus, Event, MetricsRecorder};
use orchestrator_common::types::{MetricSample, AnomalySeverity, DeviceId};
use chrono::{DateTime, Utc};
use std::mem;

// ============================================================================
// eBPF Event Structures (matching C definitions in .bpf.c files)
// All fields are little-endian as emitted by BPF programs
// ============================================================================

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct SchedSwitchEvent {
    timestamp: u64,
    cpu: u32,
    prev_pid: u32,
    next_pid: u32,
    prev_prio: u32,
    next_prio: u32,
    prev_runtime: u64,
    next_runtime: u64,
    prev_comm: [u8; 16],
    next_comm: [u8; 16],
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct SchedWakeupEvent {
    timestamp: u64,
    cpu: u32,
    pid: u32,
    target_cpu: u32,
    prio: u32,
    comm: [u8; 16],
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct SchedLbEvent {
    timestamp: u64,
    cpu: u32,
    src_cpu: u32,
    dst_cpu: u32,
    nr_tasks_moved: u32,
    imbalance: i32,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct NetPacketEvent {
    timestamp: u64,
    cpu: u32,
    ifindex: u32,
    len: u32,
    protocol: u32,
    saddr: u32,
    daddr: u32,
    sport: u16,
    dport: u16,
    direction: u8,
    tcp_flags: u8,
    pad: u16,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct NetTcpEvent {
    timestamp: u64,
    cpu: u32,
    saddr: u32,
    daddr: u32,
    sport: u16,
    dport: u16,
    seq: u32,
    ack_seq: u32,
    flags: u8,
    state: u8,
    rtt_us: u16,
    cwnd: u32,
    ssthresh: u32,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct NetDropEvent {
    timestamp: u64,
    cpu: u32,
    ifindex: u32,
    reason: u32,
    len: u32,
    saddr: u32,
    daddr: u32,
    sport: u16,
    dport: u16,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct BlockRqEvent {
    timestamp: u64,
    cpu: u32,
    dev: u64,  // dev_t is u64 on 64-bit
    sector: u32,
    nr_sectors: u32,
    rw: u8,
    flags: u8,
    pad: u16,
    latency_ns: u64,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct BlockRqCompleteEvent {
    timestamp: u64,
    cpu: u32,
    dev: u64,
    sector: u32,
    nr_sectors: u32,
    rw: u8,
    error: u8,
    pad: u16,
    latency_ns: u64,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct MemPageFaultEvent {
    timestamp: u64,
    cpu: u32,
    pid: u32,
    tid: u32,
    address: u64,
    flags: u32,
    error_code: u32,
    fault_type: u8,
    pad: [u8; 3],
    latency_ns: u64,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct MemReclaimEvent {
    timestamp: u64,
    cpu: u32,
    nid: u32,
    pages_scanned: u64,
    pages_reclaimed: u64,
    pages_dirty: u64,
    pages_writeback: u64,
    priority: u8,
    may_swap: u8,
    pad: u16,
    latency_ns: u64,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct MemCompactEvent {
    timestamp: u64,
    cpu: u32,
    nid: u32,
    pages_moved: u64,
    pages_failed: u64,
    order: u8,
    sync: u8,
    pad: u16,
    latency_ns: u64,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct MemOomEvent {
    timestamp: u64,
    cpu: u32,
    pid: u32,
    tid: u32,
    mem_cgroup_id: u64,
    total_pages: u64,
    free_pages: u64,
    comm: [u8; 16],
}

// Helper trait for safe byte parsing
trait FromBytes: Sized {
    fn from_bytes(bytes: &[u8]) -> Option<Self>;
}

impl<T> FromBytes for T
where
    T: Copy,
{
    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != mem::size_of::<T>() {
            return None;
        }
        let mut val: T = unsafe { mem::zeroed() };
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                &mut val as *mut T as *mut u8,
                mem::size_of::<T>(),
            );
        }
        Some(val)
    }
}

fn cstr_to_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).to_string()
}

/// eBPF program manager
pub struct EbpfManager {
    ebpf: Arc<Mutex<Option<Ebpf>>>,
    event_bus: EventBus,
    metrics: MetricsRecorder,
    device_id: DeviceId,
    ring_buffers: Arc<Mutex<HashMap<String, RingBuf>>>,
}

impl EbpfManager {
    pub async fn new(event_bus: EventBus) -> Result<Self> {
        let device_id = DeviceId::new(&hostname::get()?.to_string_lossy());
        
        Ok(Self {
            ebpf: Arc::new(Mutex::new(None)),
            event_bus,
            metrics: MetricsRecorder::new("ebpf"),
            device_id,
            ring_buffers: Arc::new(Mutex::new(HashMap::new())),
        })
    }
    
    /// Load all eBPF programs
    pub async fn load_programs(&self) -> Result<()> {
        let mut ebpf_guard = self.ebpf.lock().await;
        
        if ebpf_guard.is_some() {
            return Ok(());
        }
        
        // Load eBPF object files
        let mut ebpf = EbpfLoader::new()
            .set_btf_enabled(true)
            .load_file(self.get_ebpf_path("scheduler")?)?;
        
        // Load additional programs
        for name in ["network", "block", "memory"] {
            let path = self.get_ebpf_path(name)?;
            if path.exists() {
                ebpf.load_file(&path)?;
            }
        }
        
        // Attach tracepoints
        self.attach_tracepoints(&mut ebpf).await?;
        
        // Setup ring buffers
        self.setup_ring_buffers(&ebpf).await?;
        
        *ebpf_guard = Some(ebpf);
        
        self.metrics.counter("programs_loaded", 1);
        Ok(())
    }
    
    fn get_ebpf_path(&self, name: &str) -> Result<PathBuf> {
        let out_dir = env!("OUT_DIR");
        Ok(PathBuf::from(out_dir).join(format!("{}.bpf.o", name)))
    }
    
    async fn attach_tracepoints(&self, ebpf: &mut Ebpf) -> Result<()> {
        // Scheduler tracepoints (format: "category:name")
        self.attach_tp(ebpf, "sched_switch", "sched:sched_switch")?;
        self.attach_tp(ebpf, "sched_wakeup", "sched:sched_wakeup")?;
        self.attach_tp(ebpf, "sched_wakeup_new", "sched:sched_wakeup_new")?;
        self.attach_tp(ebpf, "sched_process_fork", "sched:sched_process_fork")?;
        self.attach_tp(ebpf, "sched_process_exit", "sched:sched_process_exit")?;
        self.attach_tp(ebpf, "sched_load_balance", "sched:sched_load_balance")?;
        
        // Kprobes for scheduler
        self.attach_kprobe(ebpf, "finish_task_switch", "finish_task_switch")?;
        
        // Network tracepoints
        self.attach_tp(ebpf, "net_dev_xmit", "net:net_dev_xmit")?;
        self.attach_tp(ebpf, "net_dev_queue", "net:net_dev_queue")?;
        self.attach_tp(ebpf, "netif_receive_skb", "net:netif_receive_skb")?;
        self.attach_tp(ebpf, "tcp_retransmit_skb", "tcp:tcp_retransmit_skb")?;
        self.attach_tp(ebpf, "tcp_rcv_established", "tcp:tcp_rcv_established")?;
        self.attach_tp(ebpf, "inet_sock_set_state", "sock:inet_sock_set_state")?;
        
        // Kprobes for network
        self.attach_kprobe(ebpf, "kfree_skb", "kfree_skb")?;
        
        // Block tracepoints
        self.attach_tp(ebpf, "block_rq_issue", "block:block_rq_issue")?;
        self.attach_tp(ebpf, "block_rq_complete", "block:block_rq_complete")?;
        self.attach_tp(ebpf, "block_rq_requeue", "block_rq_requeue")?;
        self.attach_tp(ebpf, "block_bio_complete", "block_bio_complete")?;
        self.attach_tp(ebpf, "block_split", "block_split")?;
        self.attach_tp(ebpf, "block_unplug", "block_unplug")?;
        self.attach_tp(ebpf, "block_rq_abort", "block_rq_abort")?;
        
        // Memory tracepoints
        self.attach_tp(ebpf, "page_fault_user", "page_fault_user")?;
        self.attach_tp(ebpf, "page_fault_kernel", "page_fault_kernel")?;
        self.attach_tp(ebpf, "page_fault_enter", "page_fault_enter")?;
        self.attach_tp(ebpf, "page_fault_exit", "page_fault_exit")?;
        self.attach_tp(ebpf, "mm_page_alloc", "mm_page_alloc")?;
        self.attach_tp(ebpf, "mm_page_free", "mm_page_free")?;
        self.attach_tp(ebpf, "mm_vmscan_reclaim_pages", "mm_vmscan_reclaim_pages")?;
        self.attach_tp(ebpf, "mm_compaction_begin", "mm_compaction_begin")?;
        self.attach_tp(ebpf, "mm_compaction_end", "mm_compaction_end")?;
        self.attach_tp(ebpf, "mm_oom_kill", "mm_oom_kill")?;
        self.attach_tp(ebpf, "mm_slab_alloc", "mm_slab_alloc")?;
        
        // Kprobes for memory
        self.attach_kprobe(ebpf, "swap_readpage", "swap_readpage")?;
        self.attach_kretprobe(ebpf, "swap_readpage", "swap_readpage_ret")?;
        self.attach_kprobe(ebpf, "shrink_slab", "shrink_slab")?;
        
        Ok(())
    }
    
    fn attach_tp(&self, ebpf: &mut Ebpf, prog_name: &str, tp_name: &str) -> Result<()> {
        let program: &mut TracePoint = ebpf.program_mut(prog_name)
            .ok_or_else(|| Error::Ebpf(aya::EbpfError::ProgramNotFound(prog_name.to_string())))?
            .try_into()?;
        
        program.attach(tp_name, prog_name)
            .map_err(|e| Error::Ebpf(e))?;
        
        Ok(())
    }
    
    fn attach_kprobe(&self, ebpf: &mut Ebpf, prog_name: &str, func_name: &str) -> Result<()> {
        let program: &mut KProbe = ebpf.program_mut(prog_name)
            .ok_or_else(|| Error::Ebpf(aya::EbpfError::ProgramNotFound(prog_name.to_string())))?
            .try_into()?;
        
        program.attach(func_name, 0)
            .map_err(|e| Error::Ebpf(e))?;
        
        Ok(())
    }
    
    fn attach_kretprobe(&self, ebpf: &mut Ebpf, prog_name: &str, func_name: &str) -> Result<()> {
        let program: &mut KRetProbe = ebpf.program_mut(prog_name)
            .ok_or_else(|| Error::Ebpf(aya::EbpfError::ProgramNotFound(prog_name.to_string())))?
            .try_into()?;
        
        program.attach(func_name, 0)
            .map_err(|e| Error::Ebpf(e))?;
        
        Ok(())
    }
    
    async fn setup_ring_buffers(&self, ebpf: &Ebpf) -> Result<()> {
        let ring_buf_names = ["scheduler_events", "network_events", "block_events", "memory_events"];
        
        for name in &ring_buf_names {
            if let Some(MapData::RingBuf(rb)) = ebpf.map(name) {
                let rb = rb.try_clone()?;
                self.ring_buffers.lock().await.insert(name.to_string(), rb);
            }
        }
        
        Ok(())
    }
    
    /// Poll all ring buffers for events
    pub async fn poll_events(&self) -> Result<()> {
        let ebpf_guard = self.ebpf.lock().await;
        let ebpf = match ebpf_guard.as_ref() {
            Some(e) => e,
            None => return Ok(()),
        };
        
        let ring_buffers = self.ring_buffers.lock().await;
        
        for (name, rb) in ring_buffers.iter() {
            while let Some(item) = rb.next() {
                let data = item.as_slice();
                self.handle_event(name, data).await?;
            }
        }
        
        Ok(())
    }
    
    async fn handle_event(&self, source: &str, data: &[u8]) -> Result<()> {
        // Parse event based on source
        match source {
            "scheduler_events" => self.handle_scheduler_event(data).await?,
            "network_events" => self.handle_network_event(data).await?,
            "block_events" => self.handle_block_event(data).await?,
            "memory_events" => self.handle_memory_event(data).await?,
            _ => {}
        }
        Ok(())
    }
    
    async fn handle_scheduler_event(&self, data: &[u8]) -> Result<()> {
        // Try parsing as different scheduler event types based on size
        if data.len() == mem::size_of::<SchedSwitchEvent>() {
            if let Some(event) = SchedSwitchEvent::from_bytes(data) {
                self.handle_sched_switch(event).await?;
                return Ok(());
            }
        }
        if data.len() == mem::size_of::<SchedWakeupEvent>() {
            if let Some(event) = SchedWakeupEvent::from_bytes(data) {
                self.handle_sched_wakeup(event).await?;
                return Ok(());
            }
        }
        if data.len() == mem::size_of::<SchedLbEvent>() {
            if let Some(event) = SchedLbEvent::from_bytes(data) {
                self.handle_sched_lb(event).await?;
                return Ok(());
            }
        }
        // Fallback: count as generic event
        self.emit_metric("scheduler", "events_total", 1.0).await?;
        Ok(())
    }
    
    async fn handle_sched_switch(&self, event: SchedSwitchEvent) -> Result<()> {
        let prev_comm = cstr_to_string(&event.prev_comm);
        let next_comm = cstr_to_string(&event.next_comm);
        
        // Emit detailed metrics
        self.emit_metric("scheduler", "context_switches", 1.0).await?;
        self.emit_metric("scheduler", "prev_pid", event.prev_pid as f64).await?;
        self.emit_metric("scheduler", "next_pid", event.next_pid as f64).await?;
        self.emit_metric("scheduler", "prev_prio", event.prev_prio as f64).await?;
        self.emit_metric("scheduler", "next_prio", event.next_prio as f64).await?;
        self.emit_metric("scheduler", "prev_runtime_ns", event.prev_runtime as f64).await?;
        self.emit_metric("scheduler", "next_runtime_ns", event.next_runtime as f64).await?;
        
        // Track per-process runtime
        self.emit_metric_with_labels(
            "scheduler", 
            "process_runtime_ns", 
            event.prev_runtime as f64,
            &[("comm", &prev_comm), ("pid", &event.prev_pid.to_string())]
        ).await?;
        
        // Emit event for anomaly detection
        self.event_bus.send(Event::MetricSampled {
            collector: "scheduler".to_string(),
            metric: "context_switch".to_string(),
            value: 1.0,
            timestamp: chrono::Utc::now(),
        })?;
        
        Ok(())
    }
    
    async fn handle_sched_wakeup(&self, event: SchedWakeupEvent) -> Result<()> {
        let comm = cstr_to_string(&event.comm);
        
        self.emit_metric("scheduler", "wakeups", 1.0).await?;
        self.emit_metric("scheduler", "wakeup_pid", event.pid as f64).await?;
        self.emit_metric("scheduler", "wakeup_target_cpu", event.target_cpu as f64).await?;
        self.emit_metric("scheduler", "wakeup_prio", event.prio as f64).await?;
        
        self.emit_metric_with_labels(
            "scheduler",
            "wakeups_by_comm",
            1.0,
            &[("comm", &comm)]
        ).await?;
        
        Ok(())
    }
    
    async fn handle_sched_lb(&self, event: SchedLbEvent) -> Result<()> {
        self.emit_metric("scheduler", "load_balance_events", 1.0).await?;
        self.emit_metric("scheduler", "lb_tasks_moved", event.nr_tasks_moved as f64).await?;
        self.emit_metric("scheduler", "lb_imbalance", event.imbalance as f64).await?;
        
        Ok(())
    }
    
    async fn handle_network_event(&self, data: &[u8]) -> Result<()> {
        if data.len() == mem::size_of::<NetPacketEvent>() {
            if let Some(event) = NetPacketEvent::from_bytes(data) {
                self.handle_net_packet(event).await?;
                return Ok(());
            }
        }
        if data.len() == mem::size_of::<NetTcpEvent>() {
            if let Some(event) = NetTcpEvent::from_bytes(data) {
                self.handle_net_tcp(event).await?;
                return Ok(());
            }
        }
        if data.len() == mem::size_of::<NetDropEvent>() {
            if let Some(event) = NetDropEvent::from_bytes(data) {
                self.handle_net_drop(event).await?;
                return Ok(());
            }
        }
        
        self.emit_metric("network", "events_total", 1.0).await?;
        Ok(())
    }
    
    async fn handle_net_packet(&self, event: NetPacketEvent) -> Result<()> {
        let direction = if event.direction == 0 { "rx" } else { "tx" };
        let protocol = match event.protocol {
            6 => "tcp",
            17 => "udp",
            _ => "other",
        };
        
        self.emit_metric("network", "packets_total", 1.0).await?;
        self.emit_metric("network", "bytes_total", event.len as f64).await?;
        self.emit_metric_with_labels(
            "network",
            "packets_by_direction",
            1.0,
            &[("direction", direction)]
        ).await?;
        self.emit_metric_with_labels(
            "network",
            "packets_by_protocol",
            1.0,
            &[("protocol", protocol)]
        ).await?;
        
        // Track per-connection (simplified - top talkers)
        if event.protocol == 6 || event.protocol == 17 {
            let key = format!("{}:{}->{}:{}", 
                u32_to_ip(event.saddr), event.sport,
                u32_to_ip(event.daddr), event.dport);
            self.emit_metric_with_labels(
                "network",
                "connection_packets",
                1.0,
                &[("conn", &key)]
            ).await?;
        }
        
        Ok(())
    }
    
    async fn handle_net_tcp(&self, event: NetTcpEvent) -> Result<()> {
        self.emit_metric("network", "tcp_events", 1.0).await?;
        self.emit_metric("network", "tcp_rtt_us", event.rtt_us as f64).await?;
        self.emit_metric("network", "tcp_cwnd", event.cwnd as f64).await?;
        self.emit_metric("network", "tcp_ssthresh", event.ssthresh as f64).await?;
        self.emit_metric("network", "tcp_flags", event.flags as f64).await?;
        self.emit_metric("network", "tcp_state", event.state as f64).await?;
        
        Ok(())
    }
    
    async fn handle_net_drop(&self, event: NetDropEvent) -> Result<()> {
        self.emit_metric("network", "drops_total", 1.0).await?;
        self.emit_metric("network", "drop_reason", event.reason as f64).await?;
        self.emit_metric("network", "drop_bytes", event.len as f64).await?;
        
        Ok(())
    }
    
    async fn handle_block_event(&self, data: &[u8]) -> Result<()> {
        if data.len() == mem::size_of::<BlockRqEvent>() {
            if let Some(event) = BlockRqEvent::from_bytes(data) {
                self.handle_block_rq(event).await?;
                return Ok(());
            }
        }
        if data.len() == mem::size_of::<BlockRqCompleteEvent>() {
            if let Some(event) = BlockRqCompleteEvent::from_bytes(data) {
                self.handle_block_rq_complete(event).await?;
                return Ok(());
            }
        }
        
        self.emit_metric("block", "events_total", 1.0).await?;
        Ok(())
    }
    
    async fn handle_block_rq(&self, event: BlockRqEvent) -> Result<()> {
        let rw_str = match event.rw {
            0 => "read",
            1 => "write",
            2 => "flush",
            3 => "discard",
            _ => "unknown",
        };
        
        self.emit_metric("block", "requests_total", 1.0).await?;
        self.emit_metric("block", "request_sectors", event.nr_sectors as f64).await?;
        self.emit_metric_with_labels(
            "block",
            "requests_by_type",
            1.0,
            &[("rw", rw_str)]
        ).await?;
        
        Ok(())
    }
    
    async fn handle_block_rq_complete(&self, event: BlockRqCompleteEvent) -> Result<()> {
        let rw_str = match event.rw {
            0 => "read",
            1 => "write",
            2 => "flush",
            3 => "discard",
            _ => "unknown",
        };
        
        self.emit_metric("block", "completions_total", 1.0).await?;
        self.emit_metric("block", "latency_ns", event.latency_ns as f64).await?;
        self.emit_metric("block", "errors", if event.error == 0 { 0.0 } else { 1.0 }).await?;
        
        self.emit_metric_with_labels(
            "block",
            "latency_by_type_ns",
            event.latency_ns as f64,
            &[("rw", rw_str)]
        ).await?;
        
        // Latency histogram buckets (us)
        let latency_us = event.latency_ns / 1000;
        let bucket = match latency_us {
            0..=10 => "0-10us",
            11..=50 => "10-50us",
            51..=100 => "50-100us",
            101..=500 => "100-500us",
            501..=1000 => "500us-1ms",
            1001..=5000 => "1-5ms",
            _ => ">5ms",
        };
        self.emit_metric_with_labels(
            "block",
            "latency_histogram",
            1.0,
            &[("bucket", bucket), ("rw", rw_str)]
        ).await?;
        
        Ok(())
    }
    
    async fn handle_memory_event(&self, data: &[u8]) -> Result<()> {
        if data.len() == mem::size_of::<MemPageFaultEvent>() {
            if let Some(event) = MemPageFaultEvent::from_bytes(data) {
                self.handle_mem_page_fault(event).await?;
                return Ok(());
            }
        }
        if data.len() == mem::size_of::<MemReclaimEvent>() {
            if let Some(event) = MemReclaimEvent::from_bytes(data) {
                self.handle_mem_reclaim(event).await?;
                return Ok(());
            }
        }
        if data.len() == mem::size_of::<MemCompactEvent>() {
            if let Some(event) = MemCompactEvent::from_bytes(data) {
                self.handle_mem_compact(event).await?;
                return Ok(());
            }
        }
        if data.len() == mem::size_of::<MemOomEvent>() {
            if let Some(event) = MemOomEvent::from_bytes(data) {
                self.handle_mem_oom(event).await?;
                return Ok(());
            }
        }
        
        self.emit_metric("memory", "events_total", 1.0).await?;
        Ok(())
    }
    
    async fn handle_mem_page_fault(&self, event: MemPageFaultEvent) -> Result<()> {
        let fault_type_str = match event.fault_type {
            0 => "major",
            1 => "minor",
            2 => "swap",
            _ => "unknown",
        };
        
        self.emit_metric("memory", "page_faults_total", 1.0).await?;
        self.emit_metric("memory", "page_fault_latency_ns", event.latency_ns as f64).await?;
        self.emit_metric("memory", "page_fault_address", event.address as f64).await?;
        self.emit_metric("memory", "page_fault_error_code", event.error_code as f64).await?;
        
        self.emit_metric_with_labels(
            "memory",
            "page_faults_by_type",
            1.0,
            &[("type", fault_type_str)]
        ).await?;
        
        self.emit_metric_with_labels(
            "memory",
            "page_fault_latency_by_type_ns",
            event.latency_ns as f64,
            &[("type", fault_type_str)]
        ).await?;
        
        // Track per-process faults
        self.emit_metric_with_labels(
            "memory",
            "page_faults_by_pid",
            1.0,
            &[("pid", &event.pid.to_string())]
        ).await?;
        
        Ok(())
    }
    
    async fn handle_mem_reclaim(&self, event: MemReclaimEvent) -> Result<()> {
        self.emit_metric("memory", "reclaim_events", 1.0).await?;
        self.emit_metric("memory", "reclaim_pages_scanned", event.pages_scanned as f64).await?;
        self.emit_metric("memory", "reclaim_pages_reclaimed", event.pages_reclaimed as f64).await?;
        self.emit_metric("memory", "reclaim_pages_dirty", event.pages_dirty as f64).await?;
        self.emit_metric("memory", "reclaim_pages_writeback", event.pages_writeback as f64).await?;
        self.emit_metric("memory", "reclaim_priority", event.priority as f64).await?;
        self.emit_metric("memory", "reclaim_may_swap", event.may_swap as f64).await?;
        self.emit_metric("memory", "reclaim_latency_ns", event.latency_ns as f64).await?;
        
        let efficiency = if event.pages_scanned > 0 {
            event.pages_reclaimed as f64 / event.pages_scanned as f64
        } else { 0.0 };
        self.emit_metric("memory", "reclaim_efficiency", efficiency).await?;
        
        Ok(())
    }
    
    async fn handle_mem_compact(&self, event: MemCompactEvent) -> Result<()> {
        self.emit_metric("memory", "compact_events", 1.0).await?;
        self.emit_metric("memory", "compact_pages_moved", event.pages_moved as f64).await?;
        self.emit_metric("memory", "compact_pages_failed", event.pages_failed as f64).await?;
        self.emit_metric("memory", "compact_order", event.order as f64).await?;
        self.emit_metric("memory", "compact_sync", event.sync as f64).await?;
        self.emit_metric("memory", "compact_latency_ns", event.latency_ns as f64).await?;
        
        let success_rate = if event.pages_moved + event.pages_failed > 0 {
            event.pages_moved as f64 / (event.pages_moved + event.pages_failed) as f64
        } else { 0.0 };
        self.emit_metric("memory", "compact_success_rate", success_rate).await?;
        
        Ok(())
    }
    
    async fn handle_mem_oom(&self, event: MemOomEvent) -> Result<()> {
        let comm = cstr_to_string(&event.comm);
        
        self.emit_metric("memory", "oom_kills", 1.0).await?;
        self.emit_metric("memory", "oom_pid", event.pid as f64).await?;
        self.emit_metric("memory", "oom_total_pages", event.total_pages as f64).await?;
        self.emit_metric("memory", "oom_free_pages", event.free_pages as f64).await?;
        
        self.emit_metric_with_labels(
            "memory",
            "oom_by_comm",
            1.0,
            &[("comm", &comm)]
        ).await?;
        
        // Emit anomaly event for OOM
        self.event_bus.send(Event::AnomalyDetected {
            anomaly_id: format!("oom-{}", event.timestamp),
            severity: AnomalySeverity::Critical,
            description: format!("OOM kill: {} (pid={})", comm, event.pid),
            metrics: std::collections::BTreeMap::from([
                ("total_pages".to_string(), event.total_pages as f64),
                ("free_pages".to_string(), event.free_pages as f64),
            ]),
        })?;
        
        Ok(())
    }
    
    async fn emit_metric(&self, collector: &str, metric: &str, value: f64) -> Result<()> {
        let sample = MetricSample {
            collector: collector.to_string(),
            metric: metric.to_string(),
            value,
            timestamp: chrono::Utc::now(),
            device_id: self.device_id.clone(),
        };
        
        self.event_bus.send(Event::MetricSampled {
            collector: sample.collector,
            metric: sample.metric,
            value: sample.value,
            timestamp: sample.timestamp,
        })?;
        
        self.metrics.gauge(&format!("{}.{}", collector, metric), value);
        Ok(())
    }
    
    async fn emit_metric_with_labels(&self, collector: &str, metric: &str, value: f64, labels: &[(&str, &str)]) -> Result<()> {
        // For now, encode labels into metric name
        let label_str = labels.iter()
            .map(|(k, v)| format!("{}_{}", k, v.replace([':', '.', '/'], "_")))
            .collect::<Vec<_>>()
            .join(";");
        let full_metric = if label_str.is_empty() {
            metric.to_string()
        } else {
            format!("{};{}", metric, label_str)
        };
        self.emit_metric(collector, &full_metric, value).await
    }

    fn u32_to_ip(addr: u32) -> String {
        format!("{}.{}.{}.{}", 
            (addr >> 24) & 0xFF,
            (addr >> 16) & 0xFF,
            (addr >> 8) & 0xFF,
            addr & 0xFF
        )
    }
    
    /// Read map values for current stats
    pub async fn read_stats(&self) -> Result<HashMap<String, f64>> {
        let mut stats = HashMap::new();
        let ebpf_guard = self.ebpf.lock().await;
        let ebpf = match ebpf_guard.as_ref() {
            Some(e) => e,
            None => return Ok(stats),
        };
        
        // Read per-CPU stats maps
        // This is simplified - real implementation would read per-CPU arrays
        
        Ok(stats)
    }
    
    /// Shutdown eBPF programs
    pub async fn shutdown(&self) {
        let mut ebpf_guard = self.ebpf.lock().await;
        if let Some(_ebpf) = ebpf_guard.take() {
            // Programs automatically detach on drop
        }
        self.ring_buffers.lock().await.clear();
        self.metrics.gauge("programs_loaded", 0.0);
    }
}