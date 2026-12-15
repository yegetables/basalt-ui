//! Shell-side split of `BasaltShell`: construction, the lightweight UI polling
//! loop, shell maintenance, and the root render dispatch.
mod construct;
mod event_loop;
mod maintenance;
mod render;
