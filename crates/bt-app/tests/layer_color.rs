//! #1226: GPU 길의 `CAMetalLayer`에 색 공간이 붙는지 창 없이 본다. 창에 붙지 않은 `NSView`에 진짜 wgpu surface를 설정한다.
//! `configure`가 레이어 색 공간을 지우므로(wgpu-hal 30 metal) 열기와 다시 설정 뒤를 모두 본다.
//! AppKit은 주 스레드를 요구해 libtest 하네스 없이 `main`에서 돌린다(Cargo.toml `harness = false`)

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    mac::layer_functions_without_a_gpu();
    mac::surface_keeps_its_tag_through_configure();
}

#[cfg(target_os = "macos")]
mod mac {
    use std::sync::Arc;

    use bt_gpu::{GpuRenderer, LayerHooks, LayerUpdate};
    use bt_render::{FontConfig, Fonts};
    use winit::platform::macos::{DetachedMetalView, LayerColorSpace};

    /// metal 레이어 하나가 주 화면의 색 공간이다
    fn assert_screen(view: &DetachedMetalView, when: &str) {
        let got = view.layer_color_spaces();
        assert!(
            matches!(got[..], [LayerColorSpace::Tagged { main_display: true, .. }]),
            "{when}: 화면 색 공간이 아니다: {got:?}"
        );
    }

    /// metal 레이어 하나가 sRGB다. 주 화면이 sRGB인 기계에서는 화면 색 공간과 가르지 못한다
    fn assert_srgb(view: &DetachedMetalView, when: &str) {
        let got = view.layer_color_spaces();
        assert!(
            matches!(got[..], [LayerColorSpace::Tagged { srgb: true, .. }]),
            "{when}: sRGB가 아니다: {got:?}"
        );
    }

    fn view() -> Arc<DetachedMetalView> {
        Arc::new(DetachedMetalView::new().expect("주 스레드에서 NSView를 만든다"))
    }

    fn hooks(view: &Arc<DetachedMetalView>) -> LayerHooks {
        let (a, b) = (view.clone(), view.clone());
        LayerHooks {
            srgb: Arc::new(move || a.set_srgb()),
            screen: Arc::new(move || b.set_screen_color_space()),
        }
    }

    fn open(view: &Arc<DetachedMetalView>, srgb: bool, layer: Option<LayerHooks>) -> Option<GpuRenderer> {
        GpuRenderer::new_for_window_colorspace(view.clone(), (64, 64), false, true, srgb, layer)
    }

    /// 크기를 바꿔 한 번 올린다. surface를 다시 설정하는 것이 목적이라 올리기 결과는 보지 않는다
    fn resize(gpu: &mut GpuRenderer, fonts: &mut Fonts, size: (u32, u32)) {
        let layer = vec![0u32; (size.0 * size.1) as usize];
        let layers = LayerUpdate {
            lower: Some(&layer),
            upper: Some(&layer),
        };
        let _ = gpu.present(fonts, size, layers, &[]);
    }

    pub fn layer_functions_without_a_gpu() {
        let v = view();
        assert!(!v.set_screen_color_space(), "metal 레이어가 없으면 거짓");
        assert!(v.add_metal_layer());
        assert_eq!(v.layer_color_spaces(), [LayerColorSpace::Untagged]);
        assert!(v.set_screen_color_space());
        assert_screen(&v, "함수를 부른 뒤");
        v.clear_color_space();
        assert_eq!(v.layer_color_spaces(), [LayerColorSpace::Untagged]);
        println!("layer_color: 레이어 함수 ok");
    }

    pub fn surface_keeps_its_tag_through_configure() {
        let mut fonts = Fonts::new(&FontConfig::default()).expect("넣어 둔 글꼴은 늘 있다");

        // 기본 설정(display-p3): 연 뒤, 투명 여부를 바꾼 뒤, 크기를 바꾼 뒤 모두 화면 색 공간이다
        let v = view();
        let Some(mut gpu) = open(&v, false, Some(hooks(&v))) else {
            // GPU가 있는 CI(macos)에서는 건너뜀이 실패다. 아니면 이 시험이 아무것도 보지 않고 통과한다
            assert!(
                std::env::var_os("BT_REQUIRE_GPU").is_none(),
                "BT_REQUIRE_GPU가 있는데 GPU surface를 열 수 없다"
            );
            println!("layer_color: 건너뜀, GPU surface를 열 수 없다");
            return;
        };
        assert_screen(&v, "기본 설정으로 연 뒤");
        v.clear_color_space();
        assert!(gpu.set_window_transparent(true));
        assert_screen(&v, "투명 여부를 바꿔 다시 설정한 뒤");
        v.clear_color_space();
        resize(&mut gpu, &mut fonts, (96, 80));
        assert_screen(&v, "크기를 바꿔 다시 설정한 뒤");
        // 창이 옮겨 갔을 때(`WindowEvent::Moved`): 다시 설정하지 않고 다시 단다
        v.clear_color_space();
        gpu.refresh_layer_color();
        assert_screen(&v, "화면을 옮긴 알림 뒤");
        drop(gpu);

        // 대조: 함수를 주지 않으면 configure가 태그를 지운다(위 확인이 configure를 실제로 지났다는 뜻)
        let v = view();
        let mut gpu = open(&v, false, None).expect("앞에서 열렸다");
        assert!(v.set_screen_color_space());
        resize(&mut gpu, &mut fonts, (96, 80));
        assert_eq!(
            v.layer_color_spaces(),
            [LayerColorSpace::Untagged],
            "configure는 태그를 지운다"
        );
        drop(gpu);

        // srgb 설정은 그대로 sRGB다
        let v = view();
        let mut gpu = open(&v, true, Some(hooks(&v))).expect("앞에서 열렸다");
        assert_srgb(&v, "srgb로 연 뒤");
        resize(&mut gpu, &mut fonts, (96, 80));
        assert_srgb(&v, "srgb, 다시 설정한 뒤");
        println!("layer_color: surface configure ok");
    }
}
