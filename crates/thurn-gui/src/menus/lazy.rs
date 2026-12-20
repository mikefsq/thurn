//! Keep the native menu model intact, but materialize GTK submenu widgets only
//! while their top-level menu is open. GTK's submenu-action handshake preserves
//! menubar keyboard navigation, mnemonics and accessibility.
use gtk::{gio, glib, prelude::*};

pub(crate) fn menubar(source: Option<&gio::MenuModel>) -> gtk::PopoverMenuBar {
    let bar = gtk::PopoverMenuBar::from_model(None::<&gio::MenuModel>);
    let model = gio::Menu::new();
    let actions = gio::SimpleActionGroup::new();
    if let Some(source) = source {
        for i in 0..source.n_items() {
            let item = gio::MenuItem::from_model(source, i);
            if let Some(submenu) = source.item_link(i, "submenu") {
                let contents = gio::Menu::new();
                let name = format!("menu-{i}");
                let action = gio::SimpleAction::new_stateful(&name, None, &false.to_variant());
                item.set_attribute_value("submenu-action", Some(&format!("lazy-menu.{name}").to_variant()));
                item.set_submenu(Some(&contents));
                let weak_bar = bar.downgrade();
                action.connect_change_state(move |action, state| {
                    let Some(open) = state.and_then(|s| s.get::<bool>()) else { return };
                    if open && contents.n_items() == 0 {
                        // Link the original model, rather than copying its items, so
                        // account, tag and window changes remain live while open.
                        contents.append_section(None, &submenu);
                        if let Some(bar) = weak_bar.upgrade() {
                            crate::marks::color_flags(bar.upcast_ref());
                        }
                    }
                    action.set_state(&open.to_variant());
                    if !open {
                        let (action, contents) = (action.downgrade(), contents.downgrade());
                        // Finish menu activation/unmapping before removing widgets.
                        glib::idle_add_local_once(move || {
                            if let (Some(action), Some(contents)) = (action.upgrade(), contents.upgrade())
                                && action.state().and_then(|s| s.get::<bool>()) == Some(false)
                            {
                                contents.remove_all();
                            }
                        });
                    }
                });
                actions.add_action(&action);
            }
            model.append_item(&item);
        }
    }
    bar.insert_action_group("lazy-menu", Some(&actions));
    bar.set_menu_model(Some(&model));
    bar
}

#[test]
#[ignore = "requires isolated GTK"]
fn menus_materialize_on_open_and_release_on_close() {
    gtk::init().unwrap();
    fn widgets(widget: &gtk::Widget) -> usize {
        1 + std::iter::successors(widget.first_child(), |w| w.next_sibling())
            .map(|child| widgets(&child)).sum::<usize>()
    }
    let app = gtk::Application::builder().application_id("dev.thurn.MenuLifetimeTest").build();
    app.register(None::<&gio::Cancellable>).unwrap();
    super::build(&app);
    let source = app.menubar().unwrap();
    let eager = gtk::PopoverMenuBar::from_model(Some(&source));
    let deferred = menubar(Some(&source));
    let (before, after) = (widgets(eager.upcast_ref()), widgets(deferred.upcast_ref()));
    println!("Full menubar widgets: eager={before}, deferred={after}");
    assert!(after * 4 < before, "closed menus should not retain their item widgets");
    drop(eager);
    drop(deferred);
    let original = gio::Menu::new();
    let submenu = gio::Menu::new();
    submenu.append(Some("First item"), Some("test.first"));
    submenu.append(Some("⚑   Red"), Some("test.first"));
    original.append_submenu(Some("_File"), &submenu);
    let bar = menubar(Some(original.upcast_ref()));
    let window = gtk::Window::builder().child(&bar).default_width(400).default_height(200).build();
    let actions = gio::SimpleActionGroup::new();
    let first = gio::SimpleAction::new("first", None);
    let activated = std::rc::Rc::new(std::cell::Cell::new(false));
    let flag = activated.clone();
    first.connect_activate(move |_, _| flag.set(true));
    actions.add_action(&first);
    window.insert_action_group("test", Some(&actions));
    window.present();
    crate::live::tests::wait(|| window.is_mapped());
    let find_label = |text: &str| crate::local_pim_test::find(bar.upcast_ref(), &|l: &gtk::Label| l.text() == text);
    assert!(find_label("First item").is_none());
    assert_eq!(super::menu_actions(original.upcast_ref()), ["test.first", "test.first"]);
    let item = bar.first_child().unwrap();
    assert!(item.activate());
    crate::live::tests::wait(|| find_label("First item").is_some());
    assert!(find_label("⚑   Red").unwrap().uses_markup());
    let label = find_label("First item").unwrap();
    let weak_label = label.downgrade();
    drop(label);
    submenu.append(Some("Added while open"), Some("test.first"));
    crate::live::tests::wait(|| find_label("Added while open").is_some());
    let popover = crate::local_pim_test::find(item.upcast_ref(), &|_: &gtk::Popover| true).unwrap();
    let label = find_label("First item").unwrap();
    let button = std::iter::successors(label.parent(), |w| w.parent())
        .find(|w| w.type_().name() == "GtkModelButton").unwrap();
    assert!(button.activate());
    drop(button);
    drop(label);
    crate::live::tests::wait(|| activated.get());
    crate::live::tests::wait(|| weak_label.upgrade().is_none());
    assert!(find_label("Added while open").is_none());
    submenu.append(Some("Added while closed"), Some("test.first"));
    assert!(item.activate());
    crate::live::tests::wait(|| find_label("Added while closed").is_some());
    popover.popdown();
    // Reopen before the deferred cleanup: it must not empty the live menu.
    assert!(item.activate());
    while glib::MainContext::default().pending() { glib::MainContext::default().iteration(false); }
    assert!(find_label("First item").is_some());
    let weak_bar = bar.downgrade();
    popover.popdown();
    crate::live::tests::wait(|| !popover.is_mapped());
    window.destroy();
    drop(window);
    drop(popover);
    drop(item);
    drop(bar);
    crate::live::tests::wait(|| weak_bar.upgrade().is_none());
}
