//! Cash-flow store in Redis. Everything in it can be calculated again, so Redis may drop
//! entries at any time, and a failure only costs the recalculation.

use crate::application::schedules::CashflowStore;
use crate::domain::error::{Error, Result};
use redis::{Client, Commands, Connection, Expiry, RedisResult};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const PREFIX: &str = "cashflow:";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
/// Generous: a busy server answers late, and one lost block leaves a portfolio without flows.
const IO_TIMEOUT: Duration = Duration::from_secs(20);
/// After a failure Redis is left alone for this long: a run makes thousands of calls.
const PAUSE: Duration = Duration::from_secs(15);

pub struct RedisCashflows {
    client: Client,
    ttl: Duration,
    idle: Mutex<Vec<Connection>>,
    paused_until: Mutex<Option<Instant>>,
}

impl RedisCashflows {
    pub fn new(url: &str, ttl: Duration) -> Result<Self> {
        Ok(Self {
            client: Client::open(url).map_err(|e| Error::new(e.to_string()))?,
            ttl,
            idle: Mutex::new(Vec::new()),
            paused_until: Mutex::new(None),
        })
    }

    fn connect(&self) -> RedisResult<Connection> {
        let c = self.client.get_connection_with_timeout(CONNECT_TIMEOUT)?;
        c.set_read_timeout(Some(IO_TIMEOUT))?;
        c.set_write_timeout(Some(IO_TIMEOUT))?;
        Ok(c)
    }

    fn with<T>(&self, f: impl Fn(&mut Connection) -> RedisResult<T>) -> Result<T> {
        let paused = *self.paused_until.lock().expect("pause lock");
        if paused.is_some_and(|until| Instant::now() < until) {
            return Err(Error::new("cash-flow store is unavailable"));
        }
        let idle = self.idle.lock().expect("pool lock").pop();
        let attempt = |mut c: Connection| f(&mut c).map(|v| (v, c));
        // the second attempt, on a new connection, is for a closed connection or a slow moment
        let result = match idle {
            Some(c) => attempt(c),
            None => self.connect().and_then(attempt),
        }
        .or_else(|_| self.connect().and_then(attempt));
        match result {
            Ok((value, c)) => {
                self.idle.lock().expect("pool lock").push(c);
                Ok(value)
            }
            Err(e) => {
                // connections of a restarted server are all dead, not just this one
                self.idle.lock().expect("pool lock").clear();
                *self.paused_until.lock().expect("pause lock") = Some(Instant::now() + PAUSE);
                eprintln!("cash-flow store: {e}; schedules are recalculated meanwhile");
                Err(Error::new("cash-flow store is unavailable"))
            }
        }
    }
}

impl CashflowStore for RedisCashflows {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let ttl = self.ttl.as_secs();
        self.with(|c| c.get_ex(format!("{PREFIX}{key}"), Expiry::EX(ttl)))
    }

    fn put(&self, key: &str, value: &[u8]) -> Result<()> {
        self.with(|c| c.set_ex(format!("{PREFIX}{key}"), value, self.ttl.as_secs()))
    }
}
