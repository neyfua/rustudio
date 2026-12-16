//! Play with a joined client whose character is mapped server-to-client but not (yet, or no longer) in the
//! client document must step without panicking (`Physics::set_client_movers` walked the missing model:
//! "the referent provided to `descendants_of` must be a part of the DOM").

use crate::game::Game;

#[test]
fn joined_play_steps_while_the_client_character_is_missing() {
    let mut game = Game::new(None);
    {
        use rbx_dom_weak::types::{CFrame, Matrix3, Variant, Vector3};
        let ws = game.doc.workspace().unwrap();
        game.doc.dom.insert(
            ws,
            rbx_dom_weak::InstanceBuilder::new("Part")
                .with_name("Baseplate")
                .with_property("Anchored", Variant::Bool(true))
                .with_property("Size", Variant::Vector3(Vector3::new(512.0, 4.0, 512.0)))
                .with_property(
                    "CFrame",
                    Variant::CFrame(CFrame::new(
                        Vector3::new(0.0, -2.0, 0.0),
                        Matrix3::identity(),
                    )),
                ),
        );
    }
    game.start_play_joined();
    let ctx = egui::Context::default();
    for _ in 0..90 {
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
    }
    assert!(game.play.is_some(), "Play stopped");
}
