//! A token of `xdg-activation`, for a program that is to come to the front for a click on its icon.
//!
//! It is asked for over a connection of its own, which is there just as long: a click on an icon is
//! rare, and what follows the icons has no window.

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::activation::v1::client::{
    xdg_activation_token_v1::{self, XdgActivationTokenV1},
    xdg_activation_v1::XdgActivationV1,
};

#[derive(Default)]
struct Token(Option<String>);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Token {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgActivationTokenV1, ()> for Token {
    fn event(
        token: &mut Self,
        _: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token: done } = event {
            token.0 = Some(done);
        }
    }
}

delegate_noop!(Token: XdgActivationV1);

/// A new one. It names neither a window nor a click: whether it is honoured is for the compositor
/// to say, which is told of the program. Waits for the compositor.
#[must_use]
pub fn token() -> Option<String> {
    let conn = Connection::connect_to_env().ok()?;
    let (globals, mut queue) = registry_queue_init::<Token>(&conn).ok()?;
    let handle = queue.handle();
    let activation: XdgActivationV1 = globals.bind(&handle, 1..=1, ()).ok()?;
    activation.get_activation_token(&handle, ()).commit();
    let mut token = Token::default();
    queue.roundtrip(&mut token).ok()?;
    token.0
}
