// Platform-independent state manager: ProfileStore, reducer, persistence.
// Must compile without the `windows` crate, so it can be built and tested on
// any OS.

pub mod json_repository;
pub mod manager;
pub mod priority;
pub mod profile_transfer;
pub mod repository;
pub mod rules;
pub mod store;

pub use json_repository::JsonFileRepository;
pub use manager::{Dispatch, PersistRequest, PersistResult, StateManager, PERSIST_DEBOUNCE};
pub use repository::{InMemoryRepository, ProfileRepository, RepoError};
pub use rules::RuleNotice;
pub use store::{
    AppRules, DevicePriority, EndpointProfile, PriorityEntry, PriorityList, ProfileStore,
    SessionEntry, Settings,
};
