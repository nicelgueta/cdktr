use crate::{exceptions::GenericError, models::AgentMeta};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::{Mutex, Notify};

/// A simple queue that can be accessed across threads. The queue
/// holds an internal Arc<Mutex<T>> to abstract the verbose handling
/// of the mutex away from the consumer
///
/// The mutex is a std one and is never held across an await.
#[derive(Clone, Debug)]
pub struct AsyncQueue<T> {
    inner: Arc<std::sync::Mutex<VecDeque<T>>>,
    /// signalled once per item added, to wake callers of `get_wait`
    item_added: Arc<Notify>,
}
impl<T> AsyncQueue<T> {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(std::sync::Mutex::new(VecDeque::new())),
            item_added: Arc::new(Notify::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<T>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Gets the next item from the queue.
    pub async fn get(&mut self) -> Option<T> {
        self.lock().pop_front()
    }

    /// Puts an item on the queue
    pub async fn put(&mut self, item: T) {
        self.lock().push_back(item);
        self.item_added.notify_one();
    }

    /// Puts an item on the queue unless it already holds `max_len` items, in
    /// which case the item is handed back.
    pub async fn try_put(&mut self, item: T, max_len: usize) -> Result<(), T> {
        {
            let mut queue = self.lock();
            if queue.len() >= max_len {
                return Err(item);
            }
            queue.push_back(item);
        }
        self.item_added.notify_one();
        Ok(())
    }

    /// Puts a block of items on the queue
    pub async fn put_multiple<I>(&self, items: I)
    where
        I: IntoIterator<Item = T>,
    {
        for item in items {
            self.lock().push_back(item);
            self.item_added.notify_one();
        }
    }

    // Puts an item at the front of the queue
    pub async fn put_front(&mut self, item: T) {
        self.lock().push_front(item);
        self.item_added.notify_one();
    }

    /// Checks whether the queue ois empty
    pub async fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    pub async fn size(&self) -> usize {
        self.lock().len()
    }

    /// Like `get`, but waits until an item is available. Any number of callers
    /// can wait at once. Cancel safe: if the returned future is dropped before
    /// completing, no item is lost and another waiter is woken in its place.
    pub async fn get_wait(&mut self) -> T {
        loop {
            let mut added = std::pin::pin!(self.item_added.notified());
            // register before checking the queue, so an item added between the
            // check and the await still wakes this caller
            added.as_mut().enable();
            if let Some(item) = self.lock().pop_front() {
                return item;
            }
            added.await;
        }
    }

    /// Dumps the whole queue into a standard vec to avoid race conditions while
    /// trying to acquire a snapshot of the queue while other processes are writing to it
    /// which would occur if retrieving one-by-one
    pub async fn dump(&mut self) -> Vec<T> {
        self.lock().drain(..).collect()
    }
}

/// Registry of live agents held by the principal.
///
/// All state is a single `HashMap<agent_id, AgentMeta>` behind one lock, so
/// there is no lock ordering to get wrong. `pop` returns the agent with the
/// highest utilisation (ties go to the most recently pushed) in O(n), which is
/// fine for the handful of agents a principal tracks.
#[derive(Clone, Debug)]
pub struct AgentRegistry {
    // agent_id -> (push sequence for tie-breaking, meta)
    agents: Arc<Mutex<HashMap<String, (usize, AgentMeta)>>>,
}

static PUSH_SEQ: AtomicUsize = AtomicUsize::new(1);

impl AgentRegistry {
    pub fn new() -> Self {
        Self {
            agents: Arc::new(Mutex::new(HashMap::new())),
        }
    }
    pub async fn is_empty(&self) -> bool {
        self.agents.lock().await.is_empty()
    }

    /// Insert or replace the entry for this agent.
    pub async fn push(&mut self, agent_meta: AgentMeta) {
        let seq = PUSH_SEQ.fetch_add(1, Ordering::Relaxed);
        self.agents
            .lock()
            .await
            .insert(agent_meta.agent_id(), (seq, agent_meta));
    }

    /// Remove and return the agent with the highest utilisation.
    pub async fn pop(&mut self) -> Result<AgentMeta, GenericError> {
        let mut agents = self.agents.lock().await;
        let top_id = agents
            .iter()
            .max_by_key(|(_, (seq, meta))| (meta.utilisation(), *seq))
            .map(|(id, _)| id.clone())
            .ok_or(GenericError::MissingAgents)?;
        Ok(agents.remove(&top_id).expect("key was just found").1)
    }

    pub async fn update_timestamp(
        &self,
        agent_id: &str,
        timestamp: i64,
    ) -> Result<(), GenericError> {
        match self.agents.lock().await.get_mut(agent_id) {
            Some((_, agent_meta)) => {
                agent_meta.update_timestamp(timestamp);
                Ok(())
            }
            None => Err(GenericError::MissingAgents),
        }
    }

    pub async fn remove(&mut self, agent_id: &str) -> Result<AgentMeta, GenericError> {
        self.agents
            .lock()
            .await
            .remove(agent_id)
            .map(|(_, meta)| meta)
            .ok_or(GenericError::MissingAgents)
    }

    /// Check if an agent's last heartbeat timestamp is older than the given threshold
    /// Returns Ok(true) if timed out, Ok(false) if still alive, Err if agent not found
    pub async fn is_agent_timed_out(
        &self,
        agent_id: &str,
        timeout_micros: i64,
        now_micros: i64,
    ) -> Result<bool, GenericError> {
        match self.agents.lock().await.get(agent_id) {
            Some((_, agent_meta)) => {
                let elapsed = now_micros - agent_meta.get_last_ping_ts();
                Ok(elapsed > timeout_micros)
            }
            None => Err(GenericError::MissingAgents),
        }
    }

    /// Get all registered agents. Returns a vector of cloned AgentMeta objects.
    /// This is useful for reporting/monitoring purposes.
    pub async fn get_all_agents(&self) -> Vec<AgentMeta> {
        self.agents
            .lock()
            .await
            .values()
            .map(|(_, meta)| meta.clone())
            .collect()
    }

    /// Increment or decrement an agent's running-task count in place.
    pub async fn update_running_tasks(
        &mut self,
        agent_id: &str,
        up: bool,
    ) -> Result<(), GenericError> {
        let mut agents = self.agents.lock().await;
        let (seq, agent_meta) = agents
            .get_mut(agent_id)
            .ok_or(GenericError::MissingAgents)?;
        match up {
            true => agent_meta.inc_running_tasks(),
            false => agent_meta.dec_running_tasks(),
        };
        // keep the old heap's tie-break: most recently updated wins
        *seq = PUSH_SEQ.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub async fn get_agent(&self, agent_id: &str) -> Result<AgentMeta, GenericError> {
        self.agents
            .lock()
            .await
            .get(agent_id)
            .map(|(_, meta)| meta.clone())
            .ok_or(GenericError::MissingAgents)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::AgentMeta;
    use tokio::time::{Duration, sleep, timeout};

    #[tokio::test]
    async fn test_async_queue_new() {
        let queue: AsyncQueue<i32> = AsyncQueue::new();
        assert!(queue.is_empty().await);
    }

    #[tokio::test]
    async fn test_async_queue_put_and_get() {
        let mut queue: AsyncQueue<i32> = AsyncQueue::new();
        queue.put(1).await;
        assert!(!queue.is_empty().await);
        let item = queue.get().await;
        assert_eq!(item, Some(1));
        assert!(queue.is_empty().await);
    }

    #[tokio::test]
    async fn test_async_queue_try_put_respects_limit() {
        let mut queue: AsyncQueue<i32> = AsyncQueue::new();
        assert_eq!(queue.try_put(1, 2).await, Ok(()));
        assert_eq!(queue.try_put(2, 2).await, Ok(()));
        assert_eq!(queue.try_put(3, 2).await, Err(3));
        queue.get().await;
        assert_eq!(queue.try_put(3, 2).await, Ok(()));
    }

    #[tokio::test]
    async fn test_async_queue_put_and_get_wait() {
        let mut queue: AsyncQueue<i32> = AsyncQueue::new();
        // spawn another coroutine to wait for 500ms before putting item on
        // queue to check that the wait works
        let mut q_clone = queue.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(200)).await;
            q_clone.put(1).await;
        });
        // check that nothing on queue - this check is almost certain to actually
        // occur before the 200 millis is up that the spawned task will take to
        // put something on the queue.
        // this is done after the spawn to prove that the item received on the queue
        // comes from another thread
        assert!(queue.is_empty().await);

        // wait on receipt of item
        let item = timeout(Duration::from_secs(1), queue.get_wait()).await;
        assert_eq!(item.unwrap(), 1);

        assert!(queue.is_empty().await);
    }

    #[tokio::test]
    async fn test_async_queue_get_wait_wakes_promptly() {
        let mut queue: AsyncQueue<i32> = AsyncQueue::new();
        let mut waiting = queue.clone();
        let waiter = tokio::spawn(async move {
            waiting.get_wait().await;
            std::time::Instant::now()
        });
        sleep(Duration::from_millis(50)).await;
        let put_at = std::time::Instant::now();
        queue.put(1).await;
        let woken_at = waiter.await.unwrap();
        assert!(woken_at - put_at < Duration::from_millis(200));
    }

    /// Every item reaches exactly one waiter, even when other waiters give up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_async_queue_concurrent_waiters() {
        const N: usize = 2000;
        let queue: AsyncQueue<usize> = AsyncQueue::new();
        let mut waiters = tokio::task::JoinSet::new();
        for _ in 0..N {
            let mut q = queue.clone();
            waiters.spawn(async move { q.get_wait().await });
            let mut q = queue.clone();
            tokio::spawn(async move {
                if let Ok(item) = timeout(Duration::from_millis(1), q.get_wait()).await {
                    q.put(item).await;
                }
            });
        }
        for i in 0..N {
            queue.clone().put(i).await;
        }
        let mut got = timeout(Duration::from_secs(10), waiters.join_all())
            .await
            .expect("a waiter was never woken");
        got.sort();
        assert_eq!(got, (0..N).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn test_async_queue_is_empty() {
        let queue: AsyncQueue<i32> = AsyncQueue::new();
        assert!(queue.is_empty().await);
        let mut queue = queue;
        queue.put(42).await;
        assert!(!queue.is_empty().await);
        queue.get().await;
        assert!(queue.is_empty().await);
    }

    #[tokio::test]
    async fn test_async_queue_size() {
        let mut q = AsyncQueue::new();
        assert_eq!(q.size().await, 0);

        q.put(1).await;
        assert_eq!(q.size().await, 1);

        let _ = q.get_wait().await;
        assert_eq!(q.size().await, 0)
    }

    #[tokio::test]
    async fn test_is_empty() {
        let mut pq = AgentRegistry::new();
        assert!(pq.is_empty().await);

        let agent = AgentMeta::new("localhost-9999".to_string(), 0);
        pq.push(agent).await;
        assert!(!pq.is_empty().await);
    }

    #[tokio::test]
    async fn test_basic_apq() {
        let mut pq = AgentRegistry::new();
        let mut agents = vec![
            AgentMeta::new("localhost-9997".to_string(), 0),
            AgentMeta::new("localhost-9998".to_string(), 0),
            AgentMeta::new("localhost-9999".to_string(), 0),
        ];
        let simulated_utilisation: Vec<usize> = vec![2, 3, 1];
        for utilisation in simulated_utilisation {
            let mut ag_meta = agents.pop().unwrap();
            for _ in 0..(utilisation.clone() as i32) {
                ag_meta.inc_running_tasks();
            }
            pq.push(ag_meta.clone()).await
        }
        // utilisation for all should be max - 0 to start
        let top = pq.pop().await.unwrap();
        assert_eq!(&top.agent_id(), "localhost-9998");

        // not putting top back on the queue so next should be id1
        let top2 = pq.pop().await.unwrap();
        assert_eq!(&top2.agent_id(), "localhost-9999");
        // put back as is
        pq.push(top2).await;

        // check is back at top
        assert_eq!(&pq.pop().await.unwrap().agent_id(), "localhost-9999")
    }

    #[tokio::test]
    async fn test_update_timestamp() {
        let mut pq = AgentRegistry::new();
        let mut agents = vec![
            AgentMeta::new("localhost-9996".to_string(), 0),
            AgentMeta::new("localhost-9997".to_string(), 0),
            AgentMeta::new("localhost-9998".to_string(), 0),
            AgentMeta::new("localhost-9999".to_string(), 0),
        ];
        let simulated_utilisation: Vec<usize> = vec![3, 4, 2, 1];
        for utilisation in simulated_utilisation {
            let mut ag_meta = agents.pop().unwrap();
            for _ in 0..(utilisation.clone() as i32) {
                ag_meta.inc_running_tasks();
            }
            pq.push(ag_meta.clone()).await
        }

        assert!(pq.update_timestamp(&"localhost-9997", 2).await.is_ok());

        // check is updated when accessed via pop
        // (third item)
        let _ = pq.pop().await;
        let _ = pq.pop().await;
        let id3 = pq.pop().await.unwrap();
        assert_eq!(id3.agent_id(), "localhost-9997".to_string());
        assert_eq!(id3.last_ping_timestamp, 2)
    }

    #[tokio::test]
    async fn test_update_timestamp_not_exist() {
        let mut pq = AgentRegistry::new();
        let agents = vec![AgentMeta::new("somedude-9999".to_string(), 0)];
        for ag_meta in agents {
            pq.push(ag_meta).await
        }
        let agent_id = "someotherdude-8999".to_string();
        assert!(pq.update_timestamp(&agent_id, 2).await.is_err());
    }

    #[tokio::test]
    async fn test_remove() {
        let mut pq = AgentRegistry::new();
        let mut agents = vec![
            AgentMeta::new("not-edit-9996".to_string(), 0),
            AgentMeta::new("not-edit-9997".to_string(), 0),
            AgentMeta::new("to-edit-9998".to_string(), 0),
            AgentMeta::new("not-edit-9999".to_string(), 0),
        ];

        let simulated_utilisation: Vec<usize> = vec![3, 4, 2, 1];
        for utilisation in simulated_utilisation {
            let mut ag_meta = agents.pop().unwrap();
            for _ in 0..(utilisation.clone() as i32) {
                ag_meta.inc_running_tasks();
            }
            pq.push(ag_meta.clone()).await
        }

        let agent_id = "to-edit-9998";
        let agent_meta = pq
            .remove(agent_id)
            .await
            .expect("Should find the agent in the priority queue");
        assert_eq!(agent_meta.agent_id(), agent_id);
        while !pq.is_empty().await {
            let am = pq
                .pop()
                .await
                .expect("Should be able to pop if queue is not empty");
            // pop should handle the stale entry in the heap so
            // this item id should not ever match the one we removed
            // above
            assert_ne!(am.agent_id(), agent_id.to_string())
        }
    }
    #[tokio::test]
    async fn test_update_running_tasks_inc() {
        let mut pq = AgentRegistry::new();
        let mut agents = vec![
            AgentMeta::new("localhost-9996".to_string(), 0),
            AgentMeta::new("localhost-9997".to_string(), 0),
            AgentMeta::new("localhost-9998".to_string(), 0),
            AgentMeta::new("localhost-9999".to_string(), 0),
        ];

        let simulated_utilisation: Vec<usize> = vec![1, 2, 3, 4];
        for utilisation in simulated_utilisation {
            let mut ag_meta = agents.pop().unwrap();
            for _ in 0..(utilisation.clone() as i32) {
                ag_meta.inc_running_tasks();
            }
            pq.push(ag_meta.clone()).await
        }

        // check increase task
        let _ = pq.update_running_tasks("localhost-9998", true).await;

        let am = pq.remove("localhost-9998").await.unwrap();
        assert_eq!(am.utilisation(), 3);
    }
    #[tokio::test]
    async fn test_update_running_tasks_dec() {
        let mut pq = AgentRegistry::new();
        let mut already_running = AgentMeta::new("localhost-9996".to_string(), 0);
        already_running.inc_running_tasks();

        assert_eq!(already_running.utilisation(), 1);
        let _ = pq.push(already_running).await;

        // put some other items in there
        let mut agents = vec![
            AgentMeta::new("localhost-9997".to_string(), 0),
            AgentMeta::new("localhost-9998".to_string(), 0),
            AgentMeta::new("localhost-9999".to_string(), 0),
        ];

        let simulated_utilisation: Vec<usize> = vec![1, 2, 3];
        for utilisation in simulated_utilisation {
            let mut ag_meta = agents.pop().unwrap();
            for _ in 0..(utilisation.clone() as i32) {
                ag_meta.inc_running_tasks();
            }
            pq.push(ag_meta.clone()).await
        }

        // check decrease task
        pq.update_running_tasks("localhost-9996", false)
            .await
            .unwrap();

        let am = pq.remove("localhost-9996").await.unwrap();
        assert_eq!(am.utilisation(), 0); // back to 0 utilisation
    }

    #[tokio::test]
    async fn test_update_running_tasks_flow() {
        // this test should show that we can update the utilisation
        // of an item which then changes it's place in the queue
        let mut pq = AgentRegistry::new();
        let mut agents = vec![
            AgentMeta::new("localhost-9996".to_string(), 0),
            AgentMeta::new("localhost-9997".to_string(), 0),
            AgentMeta::new("localhost-9998".to_string(), 0),
            AgentMeta::new("localhost-9999".to_string(), 0),
        ];

        let simulated_utilisation: Vec<usize> = vec![1, 2, 3, 4];
        for utilisation in simulated_utilisation {
            let mut ag_meta = agents.pop().unwrap();
            for _ in 0..(utilisation.clone() as i32) {
                ag_meta.inc_running_tasks();
            }
            pq.push(ag_meta.clone()).await
        }

        // assert 9996 with highest utilisation is top of the queue
        let am = pq.pop().await.expect("should be popping here");
        assert_eq!(am.agent_id(), "localhost-9996".to_string());
        pq.push(am).await;

        // simulate two tasks running on 9997 which now makes 9997 top of the queue
        pq.update_running_tasks("localhost-9997", true)
            .await
            .expect("Should be able to increase");

        pq.update_running_tasks("localhost-9997", true)
            .await
            .expect("Should be able to increase");

        // assert 9997 is now top of the queue
        let am = pq.pop().await.expect("should pop");
        assert_eq!(am.agent_id(), "localhost-9997".to_string());

        // assert 9997 does not appear in any further pops
        while !pq.is_empty().await {
            let am = pq
                .pop()
                .await
                .expect("Should be able to pop if queue is not empty");
            // pop should handle the stale entry in the heap so
            // this item id should not ever match the one we removed
            // above
            assert_ne!(am.agent_id(), "localhost-9997".to_string())
        }
    }

    #[tokio::test]
    async fn test_is_agent_timed_out_not_timed_out() {
        let mut pq = AgentRegistry::new();
        let now = 1000000; // 1 second in microseconds
        let agent_meta = AgentMeta::new("localhost-9999".to_string(), now);
        pq.push(agent_meta).await;

        let timeout_micros = 30_000_000; // 30 seconds in microseconds
        let check_time = now + 10_000_000; // 10 seconds later

        let result = pq
            .is_agent_timed_out("localhost-9999", timeout_micros, check_time)
            .await;
        assert_eq!(result.unwrap(), false); // Not timed out
    }

    #[tokio::test]
    async fn test_is_agent_timed_out_is_timed_out() {
        let mut pq = AgentRegistry::new();
        let now = 1000000; // 1 second in microseconds
        let agent_meta = AgentMeta::new("localhost-9999".to_string(), now);
        pq.push(agent_meta).await;

        let timeout_micros = 30_000_000; // 30 seconds in microseconds
        let check_time = now + 40_000_000; // 40 seconds later

        let result = pq
            .is_agent_timed_out("localhost-9999", timeout_micros, check_time)
            .await;
        assert_eq!(result.unwrap(), true); // Timed out
    }

    #[tokio::test]
    async fn test_is_agent_timed_out_exact_timeout() {
        let mut pq = AgentRegistry::new();
        let now = 1000000;
        let agent_meta = AgentMeta::new("localhost-9999".to_string(), now);
        pq.push(agent_meta).await;

        let timeout_micros = 30_000_000;
        let check_time = now + timeout_micros; // Exactly at timeout

        let result = pq
            .is_agent_timed_out("localhost-9999", timeout_micros, check_time)
            .await;
        assert_eq!(result.unwrap(), false); // Not timed out (equal, not greater)
    }

    #[tokio::test]
    async fn test_is_agent_timed_out_agent_not_found() {
        let pq = AgentRegistry::new();
        let timeout_micros = 30_000_000;
        let now = 1000000;

        let result = pq
            .is_agent_timed_out("nonexistent-agent", timeout_micros, now)
            .await;
        assert!(result.is_err()); // Should return MissingAgents error
    }

    #[tokio::test]
    async fn test_is_agent_timed_out_after_timestamp_update() {
        let mut pq = AgentRegistry::new();
        let initial_time = 1000000;
        let agent_meta = AgentMeta::new("localhost-9999".to_string(), initial_time);
        pq.push(agent_meta).await;

        let timeout_micros = 30_000_000;

        // First check - would be timed out
        let check_time_1 = initial_time + 40_000_000;
        let result_1 = pq
            .is_agent_timed_out("localhost-9999", timeout_micros, check_time_1)
            .await;
        assert_eq!(result_1.unwrap(), true);

        // Update timestamp (simulating heartbeat)
        let new_time = check_time_1 - 5_000_000; // 5 seconds before check_time_1
        pq.update_timestamp("localhost-9999", new_time)
            .await
            .unwrap();

        // Second check - should not be timed out now
        let result_2 = pq
            .is_agent_timed_out("localhost-9999", timeout_micros, check_time_1)
            .await;
        assert_eq!(result_2.unwrap(), false);
    }

    #[tokio::test]
    async fn test_get_all_agents_empty_queue() {
        let pq = AgentRegistry::new();
        let agents = pq.get_all_agents().await;
        assert_eq!(agents.len(), 0);
    }

    #[tokio::test]
    async fn test_get_all_agents_with_agents() {
        let mut pq = AgentRegistry::new();

        // Add 3 agents
        let agent1 = AgentMeta::new("agent-1".to_string(), 1000);
        let agent2 = AgentMeta::new("agent-2".to_string(), 2000);
        let agent3 = AgentMeta::new("agent-3".to_string(), 3000);

        pq.push(agent1).await;
        pq.push(agent2).await;
        pq.push(agent3).await;

        let agents = pq.get_all_agents().await;
        assert_eq!(agents.len(), 3);

        // Verify all agent IDs are present
        let agent_ids: Vec<String> = agents.iter().map(|a| a.agent_id()).collect();
        assert!(agent_ids.contains(&"agent-1".to_string()));
        assert!(agent_ids.contains(&"agent-2".to_string()));
        assert!(agent_ids.contains(&"agent-3".to_string()));
    }

    #[tokio::test]
    async fn test_get_all_agents_after_removal() {
        let mut pq = AgentRegistry::new();

        // Add 3 agents
        pq.push(AgentMeta::new("agent-1".to_string(), 1000)).await;
        pq.push(AgentMeta::new("agent-2".to_string(), 2000)).await;
        pq.push(AgentMeta::new("agent-3".to_string(), 3000)).await;

        // Remove one agent
        pq.remove("agent-2").await.unwrap();

        let agents = pq.get_all_agents().await;
        assert_eq!(agents.len(), 2);

        let agent_ids: Vec<String> = agents.iter().map(|a| a.agent_id()).collect();
        assert!(agent_ids.contains(&"agent-1".to_string()));
        assert!(agent_ids.contains(&"agent-3".to_string()));
        assert!(!agent_ids.contains(&"agent-2".to_string()));
    }

    #[tokio::test]
    async fn test_get_agent_exists() {
        let mut pq = AgentRegistry::new();
        let agent_meta = AgentMeta::new("existing-agent".to_string(), 12345);
        pq.push(agent_meta.clone()).await;

        let retrieved_agent = pq.get_agent("existing-agent").await.unwrap();
        assert_eq!(retrieved_agent.agent_id(), "existing-agent");
        assert_eq!(retrieved_agent.last_ping_timestamp, 12345);
    }

    #[tokio::test]
    async fn test_no_memory_leak_on_update_running_tasks() {
        let mut pq = AgentRegistry::new();
        let agent_id = "agent-leak-test";
        pq.push(AgentMeta::new(agent_id.to_string(), 0)).await;

        // re-registering the same agent replaces its entry
        pq.push(AgentMeta::new(agent_id.to_string(), 0)).await;
        for _ in 0..1000 {
            pq.update_running_tasks(agent_id, true).await.unwrap();
            pq.update_running_tasks(agent_id, false).await.unwrap();
        }
        assert_eq!(pq.agents.lock().await.len(), 1);

        pq.remove(agent_id).await.unwrap();
        assert!(pq.agents.lock().await.is_empty());
    }

    /// Registering an agent while the heartbeat monitor reads concurrently
    /// must not deadlock (previously push and the readers took two locks in
    /// opposite orders).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_push_and_reads_do_not_deadlock() {
        let pq = AgentRegistry::new();
        let mut handles = Vec::new();
        for i in 0..4 {
            let mut writer = pq.clone();
            handles.push(tokio::spawn(async move {
                for j in 0..2000 {
                    writer
                        .push(AgentMeta::new(format!("agent-{}", (i + j) % 8), j))
                        .await;
                }
            }));
            let reader = pq.clone();
            handles.push(tokio::spawn(async move {
                for j in 0..2000 {
                    let id = format!("agent-{}", (i + j) % 8);
                    let _ = reader.is_agent_timed_out(&id, 10, j).await;
                    let _ = reader.update_timestamp(&id, j).await;
                    let _ = reader.get_agent(&id).await;
                }
            }));
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            for h in handles {
                h.await.unwrap();
            }
        })
        .await
        .expect("deadlocked");
    }
}
