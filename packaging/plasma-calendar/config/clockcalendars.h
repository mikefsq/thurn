#pragma once

#include <QAbstractListModel>
#include <QDBusServiceWatcher>
#include <QSet>
#include <qqmlregistration.h>

// The calendars and task lists Thurn offers, with the clock's selection.
class ClockCalendars : public QAbstractListModel
{
    Q_OBJECT
    QML_ELEMENT
    // Show whatever is ticked in Thurn instead of a separate selection.
    Q_PROPERTY(bool follow READ follow WRITE setFollow NOTIFY selectionChanged)
    Q_PROPERTY(bool unsaved READ unsaved NOTIFY selectionChanged)
    // Without a list from Thurn there is nothing to start a selection from.
    Q_PROPERTY(bool canChoose READ canChoose NOTIFY selectionChanged)
    Q_PROPERTY(bool available READ available NOTIFY availableChanged)

public:
    enum Roles { NameRole = Qt::DisplayRole, AccountRole = Qt::UserRole, ColorRole, TasksRole, CheckedRole };

    explicit ClockCalendars(QObject *parent = nullptr);

    int rowCount(const QModelIndex &parent = {}) const override;
    QVariant data(const QModelIndex &index, int role) const override;
    QHash<int, QByteArray> roleNames() const override;

    bool follow() const;
    void setFollow(bool follow);
    bool unsaved() const;
    bool canChoose() const;
    bool available() const;

    Q_INVOKABLE void setChecked(int row, bool checked);
    Q_INVOKABLE void save();

Q_SIGNALS:
    void selectionChanged();
    void availableChanged();

private Q_SLOTS:
    void load();

private:
    struct Entry {
        QString id, name, account, color;
        bool tasks = false;
        bool shown = false;
    };

    void setAvailable(bool available);
    void selectionEdited();

    QList<Entry> m_entries;
    // Kept for calendars Thurn does not currently list, such as those of a
    // paused account, so saving does not forget them.
    QSet<QString> m_selected;
    QSet<QString> m_savedSelected;
    bool m_hasSelection = false;
    bool m_follow = true;
    bool m_savedFollow = true;
    bool m_available = false;
    quint64 m_request = 0;
    QDBusServiceWatcher m_watcher;
};
