//! World domain: agents.

pub mod agent;
pub(crate) mod folders;

macro_rules! current_agent_watches {
    () => {
        "EXISTS (SELECT FROM world.person WHERE watch_agent = public.lina_current_agent())"
    };
}
pub(crate) use current_agent_watches;
