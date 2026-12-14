use crate::{
    pob::modules,
    stage::UserEvent,
    util::{append_lua_package_dir, fix_script_header},
};
use anyhow::{Result, anyhow};
use mlua::{Integer, IntoLuaMulti, Lua, MultiValue, Number, Value};
use std::{
    path::PathBuf,
    sync::mpsc::{Receiver, Sender, channel},
    thread::JoinHandle,
};
use winit::event_loop::EventLoopProxy;

/// A unit of work produced by advancing the running subscripts.
pub enum SubscriptEvent {
    /// A subscript requested that a function in the main Lua instance be called on its behalf.
    Call {
        function_name: String,
        arguments: NativeMultiValue,
        /// Present for blocking calls. The return values of the callback must be sent back over it.
        reply_tx: Option<Sender<Result<NativeMultiValue>>>,
    },
    /// A subscript finished successfully.
    Finished {
        id: u64,
        return_values: NativeMultiValue,
    },
    /// A subscript errored or panicked.
    Error { id: u64, error: String },
}

#[derive(Default)]
pub struct SubscriptManager {
    next_id: u64,
    scripts: Vec<Subscript>,
    /// Used to wake the event loop when a subscript has work for the main thread.
    wake_proxy: Option<EventLoopProxy<UserEvent>>,
}

impl SubscriptManager {
    pub fn set_wake_proxy(&mut self, proxy: EventLoopProxy<UserEvent>) {
        self.wake_proxy = Some(proxy);
    }

    /// Starts a new subscript running `script_text` on its own thread and returns the id it was
    /// assigned.
    pub fn push(
        &mut self,
        script_dir: PathBuf,
        script_text: String,
        blocking_calls: Vec<String>,
        nonblocking_calls: Vec<String>,
        arguments: NativeMultiValue,
    ) -> u64 {
        let id = self.next_id;
        self.next_id += 1;

        let subscript = Subscript::new(
            id,
            script_text,
            blocking_calls,
            nonblocking_calls,
            arguments,
            script_dir,
            self.wake_proxy.clone(),
        );
        self.scripts.push(subscript);
        id
    }

    /// Advances all running subscripts by one step.
    pub fn process(&mut self) -> Vec<SubscriptEvent> {
        let mut events = vec![];

        self.scripts.retain_mut(|subscript| {
            subscript.take_call(&mut events);

            subscript.try_join().is_none_or(|event| {
                events.push(event);
                // subscript has finished or errored, remove it
                false
            })
        });

        events
    }

    /// Returns `true` if at least one subscript is running.
    pub fn has_running_subscripts(&self) -> bool {
        !self.scripts.is_empty()
    }

    /// Returns `true` if the subscript with the given id is running.
    pub fn is_running(&self, subscript_id: u64) -> bool {
        self.scripts
            .iter()
            .any(|subscript| subscript.id == subscript_id)
    }
}

/// A request sent from a subscript's thread to the main thread, asking it to invoke a function
/// defined in the main Lua instance on the subscript's behalf.
enum SubscriptCall {
    Blocking {
        function_name: String,
        arguments: NativeMultiValue,
        // used to send return values of function back to thread
        reply_tx: Sender<Result<NativeMultiValue>>,
    },
    NonBlocking {
        function_name: String,
        arguments: NativeMultiValue,
    },
}

/// A Lua script running on its own thread, in a separate `Lua` instance.
pub struct Subscript {
    id: u64,
    handle: Option<JoinHandle<anyhow::Result<NativeMultiValue>>>,
    /// Receives `SubscriptCall`s sent by the proxy functions running in the subscript's s thread.
    call_rx: Receiver<SubscriptCall>,
}

// Subscripts are lua scripts that are executed in their own instance on a separate thread.
//
// When a subscript needs to call a function defined in the main instance, a `SubscriptCall`
// message is send over a channel. At the beginning of each frame, the main thread checks for
// messages and executes the requested function with the provided arguments on behalf of the
// subscript.  For `BlockingCall`, the subscript waits for the main thread to send the return
// values of the function back over another channel.  For `NonBlockingCall`, the subscript doesn't
// wait on any return values and keeps executing the script after sending the message.  Subscripts
// are required to explicitly specify the names of all (non)-blocking function calls that appear in
// the script.
impl Subscript {
    /// Spawns a new thread, creates a fresh `Lua` instance on it, registers proxy functions for
    /// `blocking_calls` and `nonblocking_calls`, and starts running `script_text` with
    /// `arguments`.
    pub fn new(
        id: u64,
        script_text: String,
        blocking_calls: Vec<String>,
        nonblocking_calls: Vec<String>,
        arguments: NativeMultiValue,
        script_dir: PathBuf,
        wake_proxy: Option<EventLoopProxy<UserEvent>>,
    ) -> Self {
        let (call_tx, call_rx) = channel();

        let handle = std::thread::spawn(move || {
            profiling::register_thread!(format!("Subscript {id} Thread"));

            // unsafe required to load C modules (curl)
            let lua = unsafe { Lua::unsafe_new() };
            append_lua_package_dir(&lua, &script_dir.join("lua"))?;

            // register modules
            modules::register(&lua)?;

            // register a proxy for each allowed blocking call.
            // forwards the call to the main thread and blocks on `reply_rx` until the main thread
            // sends back the return values
            for function_name in blocking_calls {
                let call_tx = call_tx.clone();
                let wake_proxy = wake_proxy.clone();
                lua.globals().set(
                    function_name.clone(),
                    lua.create_function(move |_, args: MultiValue| {
                        let (reply_tx, reply_rx) = channel();
                        call_tx
                            .send(SubscriptCall::Blocking {
                                function_name: function_name.clone(),
                                arguments: args.try_into()?,
                                reply_tx,
                            })
                            .unwrap();
                        if let Some(proxy) = &wake_proxy {
                            let _ = proxy.send_event(UserEvent::Wake);
                        }
                        let return_values = reply_rx.recv().map_err(|e| anyhow!("{e}"))??;
                        Ok(return_values)
                    })?,
                )?;
            }

            // register a proxy for each allowed non-blocking call.
            // forwards the call to the main thread and returns immediately
            for function_name in nonblocking_calls {
                let call_tx = call_tx.clone();
                let wake_proxy = wake_proxy.clone();
                lua.globals().set(
                    function_name.clone(),
                    lua.create_function(move |_, args: MultiValue| {
                        call_tx
                            .send(SubscriptCall::NonBlocking {
                                function_name: function_name.clone(),
                                arguments: args.try_into()?,
                            })
                            .map_err(|e| anyhow!("{e}"))?;
                        if let Some(proxy) = &wake_proxy {
                            let _ = proxy.send_event(UserEvent::Wake);
                        }
                        Ok(())
                    })?,
                )?;
            }

            let mut script_text = script_text.into_bytes();
            fix_script_header(&mut script_text);
            let result = lua.load(script_text).call::<MultiValue>(arguments)?;
            result.try_into()
        });

        Self {
            id,
            handle: Some(handle),
            call_rx,
        }
    }

    /// Collects a pending `SubscriptCall` into `events`.
    ///
    /// Does nothing if there is no pending call.
    fn take_call(&self, events: &mut Vec<SubscriptEvent>) {
        let Ok(call) = self.call_rx.try_recv() else {
            // no pending call, or thread disconnected which is handled on join
            return;
        };

        events.push(match call {
            SubscriptCall::Blocking {
                function_name,
                arguments,
                reply_tx,
            } => SubscriptEvent::Call {
                function_name,
                arguments,
                reply_tx: Some(reply_tx),
            },
            SubscriptCall::NonBlocking {
                function_name,
                arguments,
            } => SubscriptEvent::Call {
                function_name,
                arguments,
                reply_tx: None,
            },
        });
    }

    /// If the subscript's thread has finished, joins it and returns the resulting
    /// `SubscriptEvent`.
    fn try_join(&mut self) -> Option<SubscriptEvent> {
        if !self.handle.as_ref().is_some_and(JoinHandle::is_finished) {
            return None;
        }

        let event = match self.handle.take().unwrap().join() {
            Ok(Ok(return_values)) => SubscriptEvent::Finished {
                id: self.id,
                return_values,
            },
            Ok(Err(err)) => SubscriptEvent::Error {
                id: self.id,
                error: err.to_string(),
            },
            // the thread panicked
            Err(_) => SubscriptEvent::Error {
                id: self.id,
                error: String::from("Subscript thread panicked!"),
            },
        };
        Some(event)
    }
}

/// Instance-independent stand-in for `mlua::Value`.
///
/// Values produced by one Lua instance (in particular strings) cannot be used directly with
/// another Lua instance. `NativeValue` acts as a stand-in to freely move between the main instance
/// and a subscript's instance. It only covers the types that are actually exchanged, namely `nil`,
/// booleans, numbers, and string.
#[derive(Debug)]
pub enum NativeValue {
    Nil,
    Number(Number),
    Integer(Integer),
    Boolean(bool),
    // Lua strings may not be valid UTF-8, so store as raw bytes instead of String
    String(Vec<u8>),
}

/// Instance-independent stand-in for `mlua::MultiValue`.
///
/// Used to pass function arguments and return values between the main Lua instance and a
/// subscript's Lua instance.
#[derive(Debug)]
pub struct NativeMultiValue(Vec<NativeValue>);

impl TryFrom<Value> for NativeValue {
    type Error = anyhow::Error;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        match value {
            Value::Nil => Ok(Self::Nil),
            Value::Boolean(b) => Ok(Self::Boolean(b)),
            Value::Integer(i) => Ok(Self::Integer(i)),
            Value::Number(n) => Ok(Self::Number(n)),
            Value::String(s) => Ok(Self::String(s.as_bytes().to_vec())),
            other => Err(anyhow!("Unsupported value type: {}", other.type_name())),
        }
    }
}

impl TryFrom<MultiValue> for NativeMultiValue {
    type Error = anyhow::Error;

    fn try_from(values: MultiValue) -> Result<Self, Self::Error> {
        values
            .into_iter()
            .map(NativeValue::try_from)
            .collect::<Result<_, _>>()
            .map(Self)
    }
}

impl IntoLuaMulti for NativeMultiValue {
    fn into_lua_multi(self, lua: &Lua) -> mlua::Result<MultiValue> {
        self.0
            .into_iter()
            .map(|v| match v {
                NativeValue::Nil => Ok(Value::Nil),
                NativeValue::Boolean(b) => Ok(Value::Boolean(b)),
                NativeValue::Integer(i) => Ok(Value::Integer(i)),
                NativeValue::Number(n) => Ok(Value::Number(n)),
                NativeValue::String(s) => lua.create_string(s).map(Value::String),
            })
            .collect::<mlua::Result<Vec<_>>>()
            .map(MultiValue::from_vec)
    }
}
