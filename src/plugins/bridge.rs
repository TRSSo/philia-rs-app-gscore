use std::sync::Arc;

use philia_plugin::{PluginBuilder, PluginDef};

use crate::ws_session::GsCoreBridge;

/// Philia bridge plugin forwarding messages and poke notices into [`GsCoreBridge`].
pub fn bridge_plugin(bridge: Arc<GsCoreBridge>) -> PluginDef {
  let b_msg = Arc::clone(&bridge);
  let b_gpoke = Arc::clone(&bridge);
  let b_upoke = Arc::clone(&bridge);
  let b_conn = Arc::clone(&bridge);
  let b_close = Arc::clone(&bridge);

  PluginBuilder::new(
    "GsCore 桥接",
    "将 Philia 消息与戳一戳事件通过二进制 JSON WebSocket 转发至 GsCore。",
  )
  .priority(100)
  .on_connect(move |base| {
    let b = Arc::clone(&b_conn);
    async move {
      b.set_active_client(base.client_id.clone()).await;
      Ok(())
    }
  })
  .on_close(move |base| {
    let b = Arc::clone(&b_close);
    async move {
      b.clear_active_client(&base.client_id).await;
      Ok(())
    }
  })
  .on_event("message", None, move |ctx| {
    let b = Arc::clone(&b_msg);
    async move {
      b.enqueue_message(&ctx.event, &ctx.self_info);
      Ok(())
    }
  })
  .on_event("notice", Some("group_poke"), move |ctx| {
    let b = Arc::clone(&b_gpoke);
    async move {
      b.enqueue_poke(&ctx.event, &ctx.self_info);
      Ok(())
    }
  })
  .on_event("notice", Some("user_poke"), move |ctx| {
    let b = Arc::clone(&b_upoke);
    async move {
      b.enqueue_poke(&ctx.event, &ctx.self_info);
      Ok(())
    }
  })
  .build()
}
