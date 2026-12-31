//! 组内成员：一键整理 + 自动补货。
//!
//! 打开任意背包界面，按 R 或点窗口右上那列按钮，背包 27 个存储格（9..35）自己排好：
//! 先合并同样的堆，再按物品 id 铺开；快捷栏、护甲、副手永远不动。对着容器时按钮多出
//! 整理箱子、把背包存进去、把箱子取出来——全是原版的容器点击。补货在手上那摞耗尽或工具
//! 磨穿时，从背包（其次快捷栏）把同样的一份递到手上。
//!
//! 本包自带全部实现，不依赖任何运行库包：独立成一个组，一份线性
//! 内存、一份 std、一份 handler 表。

mod button;
mod container;
mod sort;

use mod_api::{
    ClientHost, ClientTickPostEvent, Flow, GuiRenderPostEvent, Hooks,
    PayloadId,
    Registrar, RegistrationContext, ScreenKeyPressedPreEvent,
    ScreenMouseButtonPressedPreEvent, ScreenRenderPostEvent, ServerHost, ServerTickEvent,
    ServerTickPhase, TouchInputEvent,
};

#[derive(Default)]
struct Inventory;

#[mod_api::horizon_mod]
impl Hooks for Inventory {
    /// 唯一一次注册：整理请求那条通道。
    fn register(&self, r: &mut dyn Registrar, _cx: &RegistrationContext) {
        let sender = r.payload_handlers().registrar("1").play_to_server_typed::<bool>(
            PayloadId(button::SORT_CHANNEL.to_owned()),
            sort::handle_request,
        );
        button::install(sender);
    }

    /// 每个客户端 tick 一次：把排队的整理请求发出去，并推进容器点击计划。
    fn client_tick_post(&self, host: &mut dyn ClientHost, _event: &mut ClientTickPostEvent) {
        button::pump(host);
    }

    /// 整理完成的一行确认。
    fn gui_render_post(&self, host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
        if event.gui_hidden {
            return;
        }
        button::toast(host, event);
    }

    /// R 在背包界面上按下：发出整理请求并吃掉这个键。
    fn screen_key_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenKeyPressedPreEvent<'_>,
    ) -> Flow {
        button::on_key(host, event)
    }

    /// 点在按钮上：请求并吃掉点击，不让它落到下面的格子。
    fn screen_mouse_button_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseButtonPressedPreEvent<'_>,
    ) -> Flow {
        button::on_mouse(host, event)
    }

    /// 手指落在按钮上（鼠标按下在触屏上未必会发生）。
    fn touch_input(&self, host: &mut dyn ClientHost, event: &mut TouchInputEvent) -> Flow {
        button::on_touch(host, event)
    }

    /// 每个界面之后：把按钮画在面板右上。
    fn screen_render_post(&self, host: &dyn ClientHost, event: &mut ScreenRenderPostEvent<'_>) {
        button::draw(host, event)
    }

    /// 服务端 tick 末尾：跑排队的整理与补货。
    fn server_tick(&self, host: &mut dyn ServerHost, event: &mut ServerTickEvent<'_>) {
        let ServerTickPhase::ServerTickEnd {
            world_running: true,
        } = event.phase
        else {
            return;
        };
        sort::run(host);
    }
}
