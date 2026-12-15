use anyhow::{Result, anyhow};
use rand::RngExt;
use snowflake::SnowflakeIdBucket;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct MockIdGenerator {
    id: i64,
}
impl Default for MockIdGenerator {
    fn default() -> Self {
        Self::new()
    }
}
impl MockIdGenerator {
    pub fn new() -> Self {
        Self { id: 1 }
    }
    pub fn generate_id(&self) -> i64 {
        self.id
    }
    pub fn set_id(&mut self, id: i64) {
        self.id = id;
    }
}

#[derive(Clone)]
pub enum IDGenerator {
    Snowflake(Arc<Mutex<SnowflakeIdBucket>>),
    Mock(MockIdGenerator),
}

impl IDGenerator {
    pub fn generate(&mut self) -> Result<i64> {
        match self {
            // generete and pool ids (max 4092 id) : https://github.com/BinChengZhao/snowflake-rs/blob/master/src/lib.rs#L252
            IDGenerator::Snowflake(generator) => generator
                .lock()
                .map(|mut g| g.get_id())
                .map_err(|e| anyhow!(format!("generate id error: {e:?}"))),
            IDGenerator::Mock(generator) => Ok(generator.generate_id()),
        }
    }
}

// bit: smaller than 32
fn random_node(bit: u32) -> u32 {
    let mut rng = rand::rng();
    let n1: u32 = rng.random();
    let n = ((1 << bit) - 1) & n1;
    tracing::warn!("using random node num for id generator: {}", n);
    n
}

// default 10bit node
pub fn new_generator_by_ip() -> IDGenerator {
    let node = iputil::resolve_host_node(10).unwrap_or_else(|| random_node(10));
    tracing::debug!("using node num for id generator: {}", node);
    // XXX machine_id <= 5bit
    // ref. https://github.com/BinChengZhao/snowflake-rs/blob/16dec24a484852ea0706de95966dfc791e3cdcbf/src/lib.rs#L171
    let g = SnowflakeIdBucket::new((node >> 5) as i32, node as i32);
    IDGenerator::Snowflake(Arc::new(Mutex::new(g)))
}

// node_id: only lower 10bit is valid
pub fn new_generator(node_id: i32) -> IDGenerator {
    let g = SnowflakeIdBucket::new(node_id >> 5, node_id);
    IDGenerator::Snowflake(Arc::new(Mutex::new(g)))
}

// multi_thread: generate() is synchronous, so on a current_thread runtime the tasks
// would run one after another and never contend for the generator.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn thread_safe_test() {
    const TASKS: usize = 100;
    const IDS_PER_TASK: usize = 1000;
    use itertools::Itertools;
    use std::collections::HashSet;
    use tokio::task::JoinSet;

    let mut set = JoinSet::new();
    let g: Arc<Mutex<IDGenerator>> = Arc::new(Mutex::new(new_generator_by_ip()));

    let _jh = (0..TASKS)
        .map(|_j| {
            let gen2 = g.clone();
            set.spawn(async move {
                (0..IDS_PER_TASK)
                    .map(|_i| gen2.lock().unwrap().generate())
                    .collect_vec()
            })
        })
        .collect_vec();

    let mut hash = HashSet::<i64>::new();
    while let Some(res) = set.join_next().await {
        let ids: HashSet<i64> = res
            .unwrap()
            .iter()
            .map(|v| *v.iter().cloned().collect_vec().first().unwrap())
            .collect();
        hash.extend(&ids);
    }
    assert_eq!(hash.len(), TASKS * IDS_PER_TASK);
}

pub mod iputil {
    use once_cell::sync::Lazy;

    use pnet::{
        datalink,
        ipnetwork::{IpNetwork, Ipv4Network},
    };
    use std::cmp;

    pub static IP_LOCAL: Lazy<Ipv4Network> = Lazy::new(|| "127.0.0.0/8".parse().unwrap());
    static IP_LINK_LOCAL: Lazy<Ipv4Network> = Lazy::new(|| "169.254.0.0/16".parse().unwrap());
    static IP_CLASS_A: Lazy<Ipv4Network> = Lazy::new(|| "10.0.0.0/8".parse().unwrap());
    static IP_CLASS_B: Lazy<Ipv4Network> = Lazy::new(|| "172.16.0.0/12".parse().unwrap());
    static IP_CLASS_C: Lazy<Ipv4Network> = Lazy::new(|| "192.168.0.0/16".parse().unwrap());

    #[inline]
    /// `valid_bit`: max bit number for node
    pub fn resolve_host_node(valid_bit: u32) -> Option<u32> {
        let address = resolve_host_ipv4();
        address.map(|a| host_node(a, valid_bit))
    }

    pub fn resolve_host_ipv4() -> Option<Ipv4Network> {
        let mut address: Option<Ipv4Network> = None;
        let mut p = 0;
        for iface in datalink::interfaces() {
            for ip in iface.ips {
                match ip {
                    IpNetwork::V4(v4) => match priority(v4) {
                        Some(prio) if p < prio => {
                            address = Some(v4);
                            p = prio;
                        }
                        Some(p) => {
                            tracing::warn!("ipv4 address {:?} skipped (priority {})", v4, p);
                        }
                        None => {
                            tracing::debug!(
                                "ipv4 address {:?} skipped (loopback or link-local)",
                                v4
                            );
                        }
                    },
                    IpNetwork::V6(v6) => {
                        tracing::debug!(
                            "ipv6 address {:?} not supported for snowflake node num (use random)",
                            v6
                        );
                    }
                }
            }
        }
        tracing::debug!("priority: {}, ip: {:?}", p, address);
        address
    }

    #[inline]
    pub fn host_node(ip: Ipv4Network, valid_bit: u32) -> u32 {
        let host_mask = cmp::min(
            (0xffff_ffff_u64 >> ip.prefix()) as u32,
            !(0xffff_ffff_u64 << valid_bit) as u32,
        );
        u32::from(ip.ip()) & host_mask
    }
    /// Returns priority for the IP address. Higher value means more preferred.
    /// Returns None for addresses that should be skipped (loopback, link-local).
    fn priority(ip: Ipv4Network) -> Option<usize> {
        // Skip loopback and link-local addresses
        if IP_LOCAL.contains(ip.ip()) || IP_LINK_LOCAL.contains(ip.ip()) {
            return None;
        }
        // Private networks with increasing priority
        for (i, net) in [*IP_CLASS_A, *IP_CLASS_B, *IP_CLASS_C].iter().enumerate() {
            if net.contains(ip.ip()) {
                return Some(i + 1);
            }
        }
        // Global IP has highest priority
        Some(4)
    }
    #[test]
    fn host_num_test() {
        assert_eq!(host_node("192.168.254.254/24".parse().unwrap(), 8), 254);
        assert_eq!(host_node("192.168.254.254/24".parse().unwrap(), 16), 254);
        // lower 10bit
        assert_eq!(host_node("192.168.254.254/16".parse().unwrap(), 10), 0x2fe);
        assert_eq!(host_node("192.168.254.254/16".parse().unwrap(), 32), 0xfefe);
    }
    #[test]
    fn priority_test() {
        // Loopback and link-local should return None (skipped)
        assert_eq!(priority("127.168.254.254/8".parse().unwrap()), None);
        assert_eq!(priority("169.254.20.10/32".parse().unwrap()), None);
        // Private networks
        assert_eq!(priority("10.168.254.254/14".parse().unwrap()), Some(1));
        assert_eq!(priority("172.16.254.254/12".parse().unwrap()), Some(2));
        assert_eq!(priority("192.168.254.254/24".parse().unwrap()), Some(3));
        // Global IP
        assert_eq!(priority("12.168.254.254/24".parse().unwrap()), Some(4));
    }
}
