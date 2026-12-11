#[cfg(feature = "bundled-luacurl")]
pub mod luacurl;
#[cfg(feature = "bundled-luasocket")]
pub mod luasocket;
#[cfg(feature = "bundled-luazip")]
pub mod luazip;

use mlua::{Lua, Result as LuaResult};

/// Registers Rust implementations of bundled Lua modules required by PoB's Lua code,
/// or relies on `package.cpath` to resolve required modules at runtime.
pub fn register(lua: &Lua) -> LuaResult<()> {
    let _ = lua;

    #[cfg(feature = "bundled-luautf8")]
    lua.register_module("lua-utf8", luautf8::create_module(lua)?)?;

    #[cfg(feature = "bundled-luasocket")]
    lua.register_module("socket", luasocket::create_module(lua)?)?;

    #[cfg(feature = "bundled-luacurl")]
    lua.register_module("lcurl.safe", luacurl::create_module(lua)?)?;

    #[cfg(feature = "bundled-luazip")]
    lua.register_module("lzip", luazip::create_module(lua)?)?;

    Ok(())
}
