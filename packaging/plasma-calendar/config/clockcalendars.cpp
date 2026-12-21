#include "clockcalendars.h"
#include "../settings.h"

#include <QDBusArgument>
#include <QDBusConnection>
#include <QDBusMessage>
#include <QDBusPendingCallWatcher>

using namespace Thurn;

ClockCalendars::ClockCalendars(QObject *parent)
    : QAbstractListModel(parent)
    , m_watcher(Service, QDBusConnection::sessionBus(), QDBusServiceWatcher::WatchForOwnerChange)
{
    const KConfigGroup saved = settings();
    m_follow = m_savedFollow = saved.readEntry(FollowKey, true);
    m_hasSelection = saved.hasKey(CalendarsKey);
    const QStringList ids = saved.readEntry(CalendarsKey, QStringList());
    m_selected = m_savedSelected = QSet<QString>(ids.cbegin(), ids.cend());
    connect(&m_watcher, &QDBusServiceWatcher::serviceOwnerChanged, this, &ClockCalendars::load);
    QDBusConnection::sessionBus().connect(Service, Path, Interface, u"Changed"_s, this, SLOT(load()));
    load();
}

void ClockCalendars::load()
{
    auto message = QDBusMessage::createMethodCall(Service, Path, Interface, u"ListCalendars"_s);
    message.setAutoStartService(false);
    const quint64 request = ++m_request;
    auto *watcher = new QDBusPendingCallWatcher(QDBusConnection::sessionBus().asyncCall(message, 10000), this);
    connect(watcher, &QDBusPendingCallWatcher::finished, this, [this, request](QDBusPendingCallWatcher *call) {
        call->deleteLater();
        if (request != m_request) {
            return;
        }
        const QDBusMessage reply = call->reply();
        if (reply.type() != QDBusMessage::ReplyMessage || reply.signature() != QLatin1String("a(ssssbb)")) {
            setAvailable(false);
            return;
        }
        QList<Entry> entries;
        const QDBusArgument rows = reply.arguments().constFirst().value<QDBusArgument>();
        rows.beginArray();
        while (!rows.atEnd()) {
            Entry e;
            rows.beginStructure();
            rows >> e.id >> e.name >> e.account >> e.color >> e.tasks >> e.shown;
            rows.endStructure();
            entries << e;
        }
        rows.endArray();
        const auto same = [](const Entry &a, const Entry &b) {
            return a.id == b.id && a.name == b.name && a.account == b.account && a.color == b.color && a.tasks == b.tasks;
        };
        // Thurn also announces event changes. Keep the scroll position then.
        if (std::equal(entries.cbegin(), entries.cend(), m_entries.cbegin(), m_entries.cend(), same)) {
            m_entries = entries;
            selectionEdited();
        } else {
            beginResetModel();
            m_entries = entries;
            endResetModel();
            Q_EMIT selectionChanged();
        }
        setAvailable(true);
    });
}

int ClockCalendars::rowCount(const QModelIndex &parent) const
{
    return parent.isValid() ? 0 : int(m_entries.size());
}

QVariant ClockCalendars::data(const QModelIndex &index, int role) const
{
    if (!checkIndex(index, CheckIndexOption::IndexIsValid | CheckIndexOption::ParentIsInvalid)) {
        return {};
    }
    const Entry &e = m_entries.at(index.row());
    switch (role) {
    case NameRole:
        return e.name;
    case AccountRole:
        return e.account;
    case ColorRole:
        return e.color;
    case TasksRole:
        return e.tasks;
    case CheckedRole:
        return m_follow ? e.shown : m_selected.contains(e.id);
    }
    return {};
}

QHash<int, QByteArray> ClockCalendars::roleNames() const
{
    return {{NameRole, "name"}, {AccountRole, "account"}, {ColorRole, "calendarColor"}, {TasksRole, "tasks"}, {CheckedRole, "shown"}};
}

bool ClockCalendars::follow() const
{
    return m_follow;
}

void ClockCalendars::setFollow(bool follow)
{
    if (follow == m_follow || (!follow && !canChoose())) {
        return;
    }
    if (!follow && !m_hasSelection) {
        // Start from what the clock shows now.
        for (const Entry &e : std::as_const(m_entries)) {
            if (e.shown) {
                m_selected.insert(e.id);
            }
        }
        m_hasSelection = true;
    }
    m_follow = follow;
    selectionEdited();
}

bool ClockCalendars::unsaved() const
{
    return m_follow != m_savedFollow || (!m_follow && m_selected != m_savedSelected);
}

bool ClockCalendars::canChoose() const
{
    return m_hasSelection || !m_entries.isEmpty();
}

bool ClockCalendars::available() const
{
    return m_available;
}

void ClockCalendars::setAvailable(bool available)
{
    if (available != m_available) {
        m_available = available;
        Q_EMIT availableChanged();
    }
}

void ClockCalendars::setChecked(int row, bool checked)
{
    if (m_follow || row < 0 || row >= m_entries.size()) {
        return;
    }
    if (checked) {
        m_selected.insert(m_entries.at(row).id);
    } else {
        m_selected.remove(m_entries.at(row).id);
    }
    selectionEdited();
}

void ClockCalendars::selectionEdited()
{
    if (!m_entries.isEmpty()) {
        Q_EMIT dataChanged(index(0), index(int(m_entries.size()) - 1), {CheckedRole});
    }
    Q_EMIT selectionChanged();
}

void ClockCalendars::save()
{
    KConfigGroup saved = settings();
    // Notify the plugin, which may run in another process.
    if (!m_follow) {
        QStringList ids(m_selected.cbegin(), m_selected.cend());
        ids.sort();
        saved.writeEntry(CalendarsKey, ids, KConfig::Notify);
        m_savedSelected = m_selected;
    }
    saved.writeEntry(FollowKey, m_follow, KConfig::Notify);
    saved.sync();
    m_savedFollow = m_follow;
    Q_EMIT selectionChanged();
}

#include "moc_clockcalendars.cpp"
