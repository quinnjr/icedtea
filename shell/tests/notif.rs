//! Task 1: the notifier client contract — a recording mock behind
//! `NotifierCommands` drives the pure `NotifModel` stack without a bus.

use icedtea_contract::Notification;
use icedtea_shell::notif_client::{
    MockNotifier, NotifModel, NotifierCommands, mk_test_notification, test_key,
};

fn mk(app: &str, id: u32) -> Notification {
    mk_test_notification(app, id)
}

#[test]
fn mock_records_commands_and_feeds_the_model() {
    let mock = MockNotifier::with_active(vec![mk("mail", 7)]);
    let mut model = NotifModel::default();

    for n in mock.active() {
        model.apply_added(n);
    }
    assert_eq!(model.visible().len(), 1);
    assert_eq!(model.visible()[0].key.id, 7);

    mock.invoke_action(test_key(7), &model.visible()[0].actions[0]);
    mock.dismiss(test_key(7));
    model.apply_closed(test_key(7));
    assert!(model.visible().is_empty());
    // A close drops the center entry too — not just the popup.
    assert!(model.history().is_empty());

    assert_eq!(mock.invoked(), vec![(7, "default".to_string())]);
    assert_eq!(mock.dismissed(), vec![7]);
}

#[test]
fn mock_dnd_round_trip_suppresses_popups_but_keeps_history() {
    let mock = MockNotifier::default();
    let mut model = NotifModel::default();

    mock.set_dnd(true);
    model.set_dnd(mock.get_state().expect("mock stubs reads").dnd);

    model.apply_added(mk("chat", 1));
    assert!(model.visible().is_empty());
    assert_eq!(model.history().len(), 1);
    assert!(mock.dnd());
}

#[test]
fn suppression_hides_only_the_suppressed_card() {
    let mut model = NotifModel::default();
    model.apply_added(mk("chat", 1));
    model.apply_added(mk("chat", 2));
    model.set_dnd(true);

    // Unknown ids are a no-op: a suppression must never wipe the stack.
    model.apply_suppressed(test_key(999));
    assert_eq!(model.visible().len(), 2);

    model.apply_suppressed(test_key(1));
    assert_eq!(model.visible().len(), 1);
    assert_eq!(model.visible()[0].key.id, 2);
    // ...and both center entries survive the suppression.
    assert_eq!(model.history().len(), 2);
}
