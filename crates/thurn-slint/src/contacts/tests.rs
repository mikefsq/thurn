use super::*;
use crate::{files::ANSWERS, testing::Session, ui::{contacts::{AddressBookWindow, BookDialog, ImportWindow, Page}, dialogs::MessageDialog}};
use slint::{Model, platform::{Key as K, PointerEventButton, WindowEvent}};
use thurn_ical::vcard::Card;
use thurn_pim::addressbook::{self as ab, Book};
use thurn_store::{contacts::Contact, store::local_pim};

fn card(uid: &str, name: &str, email: &str) -> Card {
    let mut card = Card::new(uid, name);
    if !email.is_empty() { card.set_list("EMAIL", &[(vec![], email.into())]); }
    card
}

/// Session with these books, and the loaded window.
fn start(books: &[(&str, Vec<Card>)]) -> anyhow::Result<(Session, Vec<Book>, Rc<AddressBook>, AddressBookWindow)> {
    let s = Session::new(0)?;
    for (name, _) in books { local_pim::create_book(&s.gui.paths, name)?; }
    let stored = ab::books(&s.db, &s.gui.cfg())?;
    for (book, (_, cards)) in stored.iter().zip(books) {
        if !cards.is_empty() { local_pim::import_cards(&s.gui.paths, book, cards.clone())?; }
    }
    s.run("address-book");
    let me = open(&s.gui).unwrap();
    s.wait(|| settled(&s, &me));
    let window = s.window::<AddressBookWindow>();
    Ok((s, stored, me, window))
}

/// Rebuilding collected addresses reloads the book, which replaces the list and the status.
fn settled(s: &Session, me: &AddressBook) -> bool { !s.gui.app.contacts_reloading() && !me.loading.get() && !me.jobs.busy() }

fn answer(s: &Session, button: &str) { s.click(&s.window::<MessageDialog>(), button); }

fn names(me: &AddressBook) -> Vec<String> { me.global().get_people().iter().map(|p| p.name.into()).collect() }
fn chosen(me: &AddressBook) -> Vec<String> { me.global().get_people().iter().filter(|p| p.selected).map(|p| p.name.into()).collect() }
fn status(me: &AddressBook) -> String { me.global().get_status().into() }
fn title(me: &AddressBook) -> String { me.global().get_title().into() }

fn first(me: &AddressBook, name: &str) {
    let mut card = me.fields().get_card();
    card.first = name.into();
    me.fields().set_card(card);
}

fn search(s: &Session, me: &AddressBook, text: &str) {
    me.global().set_query(text.into());
    me.global().invoke_search();
    s.settle();
}

#[test]
fn edits_survive_navigation_reload_and_a_failed_save() -> anyhow::Result<()> {
    let (s, books, me, w) = start(&[("Friends", vec![card("a", "Alice", ""), card("b", "Bob", "")])])?;
    s.click(&w, "Alice");
    assert_eq!(title(&me), "Alice");
    first(&me, "Alina");
    search(&s, &me, "Bob");
    me.reload();
    s.wait(|| !me.loading.get());
    assert_eq!((names(&me), chosen(&me)), (vec!["Alice".into(), "Bob".into()], vec!["Alice".into()]));
    s.click(&w, "Bob");
    answer(&s, "Cancel");
    assert_eq!(chosen(&me), ["Alice"]);
    assert!(me.dirty());
    s.click(&w, "Bob");
    answer(&s, "Save");
    s.wait(|| title(&me) == "Bob");
    assert!(me.entries.borrow().iter().any(|e| e.card.name() == "Alina"));

    // Someone else saves the same card first.
    first(&me, "Rob");
    let bob = me.entries.borrow().iter().find(|e| e.card.name() == "Bob").cloned().unwrap();
    let account = s.gui.cfg().pim_account(&books[0].account)?;
    thurn_mail::send::block_on(ab::save(&account, &s.gui.paths, &books[0], Some(&bob), &bob.card))?;
    s.key(&w, "s", &[K::Control]);
    let alert = s.window::<MessageDialog>();
    assert_eq!(alert.get_heading(), "Address book operation failed");
    answer(&s, "Close");
    assert!(me.dirty() && me.fields().get_card().first == "Rob");

    // Closing the window asks too. An invalid card cannot be saved.
    first(&me, " ");
    s.key(&w, K::Escape, &[]);
    answer(&s, "Save");
    assert_eq!(s.window::<MessageDialog>().get_heading(), "Not saved");
    answer(&s, "Close");
    assert!(me.current() && me.dirty());
    let quits = Rc::new(std::cell::Cell::new(0));
    for (button, count) in [("Cancel", 0), ("Discard", 1)] {
        let q = quits.clone();
        assert!(prevents_quit(&s.gui, move |_| q.set(q.get() + 1)));
        s.settle();
        answer(&s, button);
        s.settle();
        assert_eq!(quits.get(), count);
    }
    assert!(!me.current() && open(&s.gui).is_none());
    let closed = Rc::downgrade(&me);
    drop((me, w));
    s.wait(|| closed.upgrade().is_none());
    Ok(())
}

#[test]
fn selection_follows_clicks_keys_and_search() -> anyhow::Result<()> {
    let people = ["Ann", "Bob Brown", "Bob Smith", "Cleo"].map(|n| card(n, n, &format!("{}@example.org", n.replace(' ', "."))));
    let (s, _, me, w) = start(&[("Friends", people.to_vec())])?;
    s.shot(&w, "empty");
    s.wait(|| status(&me) == "4 contacts, 0 collected addresses");
    s.click(&w, "Bob Brown");
    me.click(2, true, false);
    assert_eq!(chosen(&me), ["Bob Brown", "Bob Smith"]);
    assert_eq!((me.global().get_page(), me.global().get_about().as_str()), (Page::None, "2 selected · 2 recipients"));
    assert!(me.global().get_can_write() && !me.global().get_can_delete());
    s.shot(&w, "many");
    search(&s, &me, "bob");
    assert_eq!(chosen(&me).len(), 2);
    search(&s, &me, "bob s");
    assert_eq!((names(&me), title(&me)), (vec!["Bob Smith".to_owned()], "Bob Smith".to_owned()));
    search(&s, &me, "");
    assert_eq!(chosen(&me), ["Bob Smith"]);
    me.reload();
    s.wait(|| !me.loading.get());
    assert_eq!(chosen(&me), ["Bob Smith"]);
    // The only selected row clears on a second click.
    s.click(&w, "Bob Smith");
    assert!(chosen(&me).is_empty() && me.global().get_page() == Page::None);
    s.click(&w, "Ann");
    // Below the last row.
    for event in [
        WindowEvent::PointerPressed { position: slint::LogicalPosition::new(350., 600.), button: PointerEventButton::Left },
        WindowEvent::PointerReleased { position: slint::LogicalPosition::new(350., 600.), button: PointerEventButton::Left },
    ] { w.window().dispatch_event(event); }
    assert!(chosen(&me).is_empty());
    s.click(&w, "Ann");
    s.key(&w, K::DownArrow, &[]);
    assert_eq!(chosen(&me), ["Bob Brown"]);
    s.key(&w, K::DownArrow, &[K::Shift]);
    assert_eq!(chosen(&me), ["Bob Brown", "Bob Smith"]);
    s.key(&w, "a", &[K::Control]);
    assert_eq!(chosen(&me).len(), 4);
    s.key(&w, K::Home, &[]);
    s.key(&w, K::Delete, &[]);
    let ask = s.window::<MessageDialog>();
    assert_eq!((ask.get_heading().as_str(), ask.get_detail().as_str()), ("Delete Ann?", "This permanently deletes the contact from Friends on this computer."));
    answer(&s, "Delete");
    s.wait(|| names(&me).len() == 3);
    s.wait(|| !me.jobs.busy());
    assert!(chosen(&me).is_empty());
    Ok(())
}

#[test]
fn new_cards_choose_their_book_and_lists_resolve_members() -> anyhow::Result<()> {
    let (s, books, me, w) = start(&[("A", vec![card("common", "Alice", "alice@example.org")]), ("B", vec![card("common", "Bea", "bea@example.org")])])?;
    s.key(&w, "n", &[K::Control]);
    s.wait(|| me.global().get_page() == Page::Person);
    me.global().invoke_pick_destination(1);
    // The name has the focus.
    for c in "Chris".chars() { s.key(&w, c.to_string(), &[]); }
    assert_eq!(me.fields().get_card().first, "Chris");
    let offers = || me.fields().get_offers().iter().map(|o| o.title.to_string()).collect::<Vec<_>>();
    assert!(offers().contains(&"Job title".into()) && !offers().contains(&"Email".into()));
    me.fields().invoke_add("job".into());
    s.settle();
    for c in "Boss".chars() { s.key(&w, c.to_string(), &[]); }
    assert_eq!(me.fields().get_card().job, "Boss");
    assert!(!offers().contains(&"Job title".into()));
    let email = me.fields().get_sections().row_data(0).unwrap().rows;
    let mut row = email.row_data(0).unwrap();
    row.value = "chris@example.org".into();
    email.set_row_data(0, row);
    me.reload();
    s.wait(|| !me.loading.get());
    assert_eq!(me.destination.get(), Some(books[1].id));
    s.shot(&w, "new-contact");
    s.click(&w, "Save");
    s.wait(|| title(&me) == "Chris");
    assert!(matches!(&*me.editing.borrow(), Editing::Old(e) if e.book == books[1].id && e.card.text("TITLE") == "Boss"));

    s.wait(|| !me.saving.get());
    s.click(&w, "New List");
    s.wait(|| me.global().get_page() == Page::List);
    let mut list = me.global().get_list();
    list.members = "Bea\nbea@example.org".into();
    me.global().set_list(list);
    assert!(me.card_from_form().is_err());
    me.global().invoke_pick_destination(1);
    assert!(me.global().get_member_status().contains("1 duplicate"));
    s.click(&w, "Find a contact in this address book");
    for c in "ch".chars() { s.key(&w, c.to_string(), &[]); }
    s.shot(&w, "new-list");
    s.key(&w, K::Return, &[]);
    assert!(me.global().get_list().members.ends_with("\nChris <chris@example.org>"));
    s.click(&w, "Save");
    s.wait(|| title(&me) == "New List" && !me.saving.get());
    s.click(&w, "Write");
    let ask = s.window::<MessageDialog>();
    assert_eq!(ask.get_heading(), "Write to 2 recipients?");
    assert!(ask.get_detail().contains("Lists · New List"));
    answer(&s, "Cancel");

    // A known sender opens the stored card, an unknown one a filled form.
    add(&s.gui, "Somebody", "BEA@example.org");
    s.wait(|| title(&me) == "Bea");
    assert_eq!(status(&me), "BEA@example.org is already in the address book");
    add(&s.gui, "", "zed@example.org");
    s.wait(|| title(&me) == "New contact");
    assert_eq!(me.card_from_form().unwrap().2.name(), "zed");
    Ok(())
}

#[test]
fn import_is_reviewed_and_collected_addresses_become_contacts() -> anyhow::Result<()> {
    let (s, books, me, w) = start(&[("A", vec![Card::new("same", "Original")]), ("B", vec![])])?;
    let bad = s.dir.path().join("bad.vcf");
    std::fs::write(&bad, "hello")?;
    open_file(&s.gui, &bad);
    let alert = s.window::<MessageDialog>();
    assert_eq!((alert.get_heading().as_str(), alert.get_detail().as_str()), ("Cannot open bad.vcf", "This file contains no vCard contacts."));
    answer(&s, "Close");
    let file = s.dir.path().join("contacts.vcf");
    std::fs::write(&file, Card::new("same", "Changed").to_string())?;
    ANSWERS.with_borrow_mut(|a| a.push_back(vec![file]));
    s.click(&w, "Import…");
    let dialog = s.window::<ImportWindow>();
    s.wait(|| dialog.get_has_matches());
    assert!(!dialog.get_ready());
    s.shot(&dialog, "import");
    s.click(&dialog, "Replace cards with matching IDs");
    s.wait(|| dialog.get_ready());
    assert_eq!((dialog.get_action().as_str(), dialog.get_summary().as_str()), ("Import and Replace", "0 new · 1 to replace · 0 skipped"));
    dialog.set_book(1);
    dialog.invoke_book_picked();
    s.wait(|| dialog.get_ready());
    assert!(!dialog.get_replace() && !dialog.get_has_matches());
    s.click(&dialog, "Import");
    s.wait(|| settled(&s, &me) && me.entries.borrow().len() == 2);
    assert!(me.entries.borrow().iter().any(|e| e.book == books[1].id && e.card.name() == "Changed"));

    s.click(&w, "B");
    let out = s.dir.path().join("out.vcf");
    ANSWERS.with_borrow_mut(|a| a.push_back(vec![out.clone()]));
    s.click(&w, "Export…");
    answer(&s, "Choose File…");
    s.wait(|| status(&me) == "Exported 1 vCards from B · On this computer");
    assert!(std::fs::read_to_string(out)?.contains("Changed"));

    s.click(&w, "Collected Addresses");
    me.collected.replace(vec![Contact {
        name: Some("Sender".into()), email: "sender@example.org".into(), sent: 1, received: 0,
        last: 1000, in_book: false, members: vec![], forgotten: false, last_sent: 1000,
    }]);
    me.refresh(&[]);
    s.click(&w, "Sender");
    assert!(me.global().get_page() == Page::Collected && me.global().get_about().contains("you wrote to them once"));
    assert_eq!(me.global().get_delete_text(), "Remove…");
    s.shot(&w, "collected");
    s.click(&w, "Save as Contact…");
    s.wait(|| me.global().get_page() == Page::Person);
    assert_eq!(me.card_from_form().unwrap().2.emails()[0].1, "sender@example.org");
    Ok(())
}

#[test]
fn a_saved_card_keeps_the_search_and_the_scroll_position() -> anyhow::Result<()> {
    let people = (0..120).map(|n| Card::new(&n.to_string(), &format!("Person {n:03}"))).chain([Card::new("other", "Other")]).collect();
    let (s, _, me, w) = start(&[("Test", people)])?;
    search(&s, &me, "Person");
    s.shot(&w, "scroll-before");
    me.global().set_people_y(-1350.);
    s.settle();
    s.click(&w, "Person 035");
    let y = me.global().get_people_y();
    assert!(y < -1000., "{y}");
    first(&me, "Changed");
    s.click(&w, "Save");
    s.wait(|| title(&me) == "Changed 035" && !me.saving.get());
    s.shot(&w, "scroll-after");
    assert_eq!(me.global().get_query(), "Person");
    assert_eq!(chosen(&me), ["Changed 035"]);
    assert!((me.global().get_people_y() - y).abs() < 2., "{y} became {}", me.global().get_people_y());
    Ok(())
}

#[test]
fn local_books_are_created_renamed_and_deleted() -> anyhow::Result<()> {
    let (s, _, me, w) = start(&[])?;
    let books = || me.global().get_books().iter().map(|b| b.name.to_string()).collect::<Vec<_>>();
    assert_eq!(books(), ["Collected Addresses"]);
    s.click(&w, "New Contact");
    assert_eq!(s.window::<MessageDialog>().get_heading(), "No address book");
    answer(&s, "Close");
    s.click(&w, "+ Local Address Book");
    let dialog = s.window::<BookDialog>();
    s.shot(&dialog, "new-book");
    for c in "  Offline".chars() { s.key(&dialog, c.to_string(), &[]); }
    s.key(&dialog, K::Return, &[]);
    s.wait(|| books() == ["All Address Books", "Offline", "Collected Addresses"] && me.global().get_local_book());
    s.wait(|| !me.jobs.busy());
    s.click(&w, "Rename local address book");
    let dialog = s.window::<BookDialog>();
    assert_eq!(dialog.get_name(), "Offline");
    s.key(&dialog, "X", &[]);
    s.click(&dialog, "Rename");
    s.wait(|| books()[1] == "X" && !me.jobs.busy());
    s.click(&w, "Delete local address book");
    answer(&s, "Delete");
    s.wait(|| books() == ["Collected Addresses"]);
    Ok(())
}

#[test]
fn every_field_comes_back_from_the_form() -> anyhow::Result<()> {
    let raw = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:full\r\nFN:Dr. Ann Mary Lee\r\nN:Lee;Ann;Mary;Dr.;Jr.\r\nORG:Acme;Sales\r\nTITLE:Boss\r\n\
        NICKNAME:Annie\r\nEMAIL;TYPE=home:ann@example.org\r\nTEL;TYPE=cell:123\r\nADR;TYPE=home:box;ext;Main 1\\nFloor 2;Town;ST;999;Land\r\n\
        URL:https://example.org\r\nBDAY:1980-03-15\r\nNOTE:Hello\\nthere\r\nX-KEEP:me\r\nEND:VCARD\r\n";
    let (s, _, me, w) = start(&[("A", vec![thurn_ical::vcard::parse(raw).unwrap()])])?;
    w.window().set_size(slint::LogicalSize::new(1100., 1100.));
    s.click(&w, "Dr. Ann Mary Lee");
    let photo = s.dir.path().join("photo.png");
    image::RgbImage::from_pixel(900, 300, image::Rgb([200, 40, 40])).save(&photo)?;
    s.click(&w, "Add Field");
    s.shot(&w, "add-field");
    s.key(&w, K::Escape, &[]);
    ANSWERS.with_borrow_mut(|a| a.push_back(vec![photo]));
    me.fields().invoke_add("photo".into());
    s.wait(|| me.dirty());
    s.shot(&w, "full");
    let stored = me.card_from_form().unwrap().2;
    let (bytes, mime) = stored.photo().unwrap();
    let small = image::load_from_memory(&bytes)?;
    assert_eq!((mime.as_str(), small.width()), ("image/jpeg", 512));
    assert_eq!(stored.text("X-KEEP"), "me");
    let address = &stored.postal()[0];
    assert_eq!((address.pobox.as_str(), address.street.as_str(), address.country.as_str()), ("box", "Main 1\nFloor 2", "Land"));
    me.fields().invoke_remove_photo();
    assert!(!me.dirty());

    let set = |section: usize, value: &str| {
        let rows = me.fields().get_sections().row_data(section).unwrap().rows;
        let mut row = rows.row_data(0).unwrap();
        row.value = value.into();
        rows.set_row_data(0, row);
    };
    set(0, "nobody");
    assert_eq!(me.card_from_form().unwrap_err(), "nobody: not an email address");
    s.click(&w, "Revert");
    assert!(!me.dirty());
    me.fields().invoke_add("X-ABDATE".into());
    set(4, "soon");
    assert_eq!(me.card_from_form().unwrap_err(), "soon: use a date like 2010-06-12");
    // Own words as a label.
    me.fields().invoke_remove(4, 0);
    let phone = || me.fields().get_sections().row_data(1).unwrap().rows.row_data(0).unwrap();
    s.click(&w, "Phone label");
    for _ in 0..12 { if !phone().custom { s.key(&w, K::DownArrow, &[]); } }
    assert!(phone().custom);
    for c in " boat ".chars() { s.key(&w, c.to_string(), &[]); }
    s.shot(&w, "custom-label");
    assert_eq!(me.card_from_form().unwrap().2.fields("TEL")[0].label, "boat");
    w.window().set_size(slint::LogicalSize::new(790., 500.));
    s.shot(&w, "small");
    ANSWERS.with_borrow_mut(|a| a.push_back(vec![]));
    s.click(&w, "More toolbar actions");
    s.shot(&w, "more-menu");
    s.click(&w, "Import…");
    Ok(())
}

#[test]
fn completion_notice_does_not_reload_synced_address_book() -> anyhow::Result<()> {
    use thurn_app::Ui;
    let (s, _, me, _) = start(&[("Friends", vec![card("a", "Alice", "a@example.org")])])?;
    s.gui.contacts_synced("Up to date");
    s.wait(|| !me.loading.get());
    s.gui.contacts_loaded(false);
    assert!(!me.loading.get());
    assert_eq!(names(&me), ["Alice"]);
    // Independent address-book changes still request a full reload.
    s.gui.contacts_loaded(true);
    assert!(me.loading.get());
    s.wait(|| !me.loading.get());
    assert_eq!(names(&me), ["Alice"]);
    Ok(())
}
