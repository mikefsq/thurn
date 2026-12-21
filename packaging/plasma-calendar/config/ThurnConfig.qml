pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls as QQC2
import QtQuick.Layouts

import dev.thurn.plasmacalendar
import org.kde.kcmutils as KCMUtils
import org.kde.kirigami as Kirigami

KCMUtils.ScrollViewKCM {
    id: root

    // The clock's settings window reads this property and calls saveConfig().
    property bool unsavedChanges: calendars.unsaved

    function saveConfig() {
        calendars.save();
    }

    ClockCalendars {
        id: calendars
    }

    header: ColumnLayout {
        spacing: Kirigami.Units.smallSpacing

        Kirigami.InlineMessage {
            Layout.fillWidth: true
            visible: !calendars.available
            text: "Thurn is not running or needs an update. Start it to see its calendars."
        }
        QQC2.RadioButton {
            text: "Show the calendars ticked in Thurn"
            checked: calendars.follow
            onClicked: {
                calendars.follow = true;
                checked = Qt.binding(() => calendars.follow);
            }
        }
        QQC2.RadioButton {
            text: "Choose calendars for the clock"
            enabled: calendars.canChoose
            checked: !calendars.follow
            onClicked: {
                calendars.follow = false;
                checked = Qt.binding(() => !calendars.follow);
            }
        }
    }

    view: ListView {
        id: list

        activeFocusOnTab: true
        clip: true
        model: calendars

        section.property: "account"
        section.delegate: Kirigami.ListSectionHeader {
            required property string section
            width: ListView.view.width
            text: section
        }

        delegate: QQC2.CheckDelegate {
            id: row

            required property int index
            required property string name
            required property color calendarColor
            required property bool tasks
            required property bool shown

            width: ListView.view.width
            enabled: !calendars.follow
            text: tasks ? name + " (tasks)" : name
            checked: shown
            onClicked: {
                calendars.setChecked(index, checked);
                checked = Qt.binding(() => row.shown);
            }

            contentItem: RowLayout {
                spacing: Kirigami.Units.smallSpacing

                Rectangle {
                    Layout.preferredWidth: Kirigami.Units.gridUnit / 2
                    Layout.preferredHeight: width
                    radius: width / 2
                    color: row.calendarColor
                }
                QQC2.Label {
                    Layout.fillWidth: true
                    text: row.text
                    elide: Text.ElideRight
                }
            }
        }
    }
}
