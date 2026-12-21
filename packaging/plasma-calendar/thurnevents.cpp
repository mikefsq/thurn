#include "thurnevents.h"
#include "settings.h"

#include <QCryptographicHash>
#include <QDBusArgument>
#include <QDBusConnection>
#include <QDBusMessage>
#include <QDBusPendingCallWatcher>
#include <QDataStream>
#include <QIODevice>
#include <QMultiHash>

using namespace Thurn;

namespace
{
constexpr int Timeout = 10000;
constexpr uint Task = 1;
// Plasma rebuilds the whole month for each eventRemoved, and cells discarded by
// one rebuild still react to the next. Removing events one by one freezes the
// panel, so all rows share one ID and a single signal removes them.
const QString Rows = u"thurn"_s;
}

ThurnEventsPlugin::ThurnEventsPlugin(QObject *parent)
    : CalendarEvents::CalendarEventsPlugin(parent)
    , m_watcher(Service, QDBusConnection::sessionBus(),
                QDBusServiceWatcher::WatchForRegistration | QDBusServiceWatcher::WatchForUnregistration)
    , m_settings(KConfigWatcher::create(config()))
{
    // Coalesce a burst of changes during a sync into one request.
    m_reload.setSingleShot(true);
    m_reload.setInterval(500);
    connect(&m_reload, &QTimer::timeout, this, [this] { fetch(true); });
    connect(&m_watcher, &QDBusServiceWatcher::serviceRegistered, this, &ThurnEventsPlugin::scheduleReload);
    // Without Thurn the rows can no longer be kept current.
    connect(&m_watcher, &QDBusServiceWatcher::serviceUnregistered, this, &ThurnEventsPlugin::clear);
    connect(m_settings.data(), &KConfigWatcher::configChanged, this, &ThurnEventsPlugin::scheduleReload);
    QDBusConnection::sessionBus().connect(Service, Path, Interface, u"Changed"_s, this, SLOT(scheduleReload()));
}

void ThurnEventsPlugin::loadEventsForDateRange(const QDate &startDate, const QDate &endDate)
{
    // Plasma discards earlier rows when it asks for a new range.
    m_start = startDate;
    m_end = endDate;
    m_shown = false;
    m_fingerprint.clear();
    m_reload.stop();
    fetch(false);
}

void ThurnEventsPlugin::scheduleReload()
{
    if (m_start.isValid()) {
        m_reload.start();
    }
}

void ThurnEventsPlugin::clear()
{
    ++m_request;
    m_fingerprint.clear();
    removeRows();
}

void ThurnEventsPlugin::removeRows()
{
    if (m_shown) {
        m_shown = false;
        Q_EMIT eventRemoved(Rows);
    }
}

void ThurnEventsPlugin::fetch(bool replace)
{
    if (!m_start.isValid() || !m_end.isValid()) {
        return;
    }
    auto message = QDBusMessage::createMethodCall(Service, Path, Interface, u"GetEvents"_s);
    const KConfigGroup saved = settings();
    message << m_start.toString(Qt::ISODate) << m_end.toString(Qt::ISODate) << saved.readEntry(FollowKey, true)
            << saved.readEntry(CalendarsKey, QStringList());
    // Never start Thurn from the panel.
    message.setAutoStartService(false);
    const quint64 request = ++m_request;
    auto *watcher = new QDBusPendingCallWatcher(QDBusConnection::sessionBus().asyncCall(message, Timeout), this);
    connect(watcher, &QDBusPendingCallWatcher::finished, this, [this, request, replace](QDBusPendingCallWatcher *call) {
        call->deleteLater();
        if (request != m_request) {
            return;
        }
        const QDBusMessage reply = call->reply();
        if (reply.type() != QDBusMessage::ReplyMessage || reply.arguments().size() != 1
            || reply.signature() != QLatin1String("a(sssxxbssu)")) {
            return;
        }
        QMultiHash<QDate, CalendarEvents::EventData> data;
        QByteArray contents;
        QDataStream fingerprint(&contents, QIODevice::WriteOnly);
        const QDBusArgument rows = reply.arguments().constFirst().value<QDBusArgument>();
        rows.beginArray();
        while (!rows.atEnd()) {
            QString day, uid, title, location, color;
            qint64 start = 0, end = 0;
            bool allDay = false;
            uint kind = 0;
            rows.beginStructure();
            rows >> day >> uid >> title >> start >> end >> allDay >> location >> color >> kind;
            rows.endStructure();
            const QDate date = QDate::fromString(day, Qt::ISODate);
            if (!date.isValid() || uid.isEmpty()) {
                continue;
            }
            fingerprint << day << uid << title << location << color << start << end << allDay << kind;
            CalendarEvents::EventData event;
            event.setUid(Rows);
            event.setTitle(title);
            event.setLocation(location);
            event.setEventColor(color);
            event.setIsAllDay(allDay);
            event.setIsMinor(false);
            event.setEventType(kind == Task ? CalendarEvents::EventData::Todo : CalendarEvents::EventData::Event);
            event.setStartDateTime(QDateTime::fromSecsSinceEpoch(start));
            // An all-day end is exclusive in iCalendar and inclusive here.
            event.setEndDateTime(QDateTime::fromSecsSinceEpoch(allDay && end > start ? end - 1 : end));
            data.insert(date, event);
        }
        rows.endArray();
        const QByteArray digest = QCryptographicHash::hash(contents, QCryptographicHash::Sha256);
        if (replace && digest == m_fingerprint) {
            return;
        }
        // Recorded only once the rows are in place, so a request that replaces
        // this one cannot mistake an emptied calendar for a current one.
        m_fingerprint.clear();
        removeRows();
        if (data.isEmpty()) {
            m_fingerprint = digest;
            return;
        }
        // Let Plasma delete the discarded cells before the new rows arrive.
        QTimer::singleShot(0, this, [this, request, data, digest] {
            if (request == m_request) {
                m_shown = true;
                m_fingerprint = digest;
                Q_EMIT dataReady(data);
            }
        });
    });
}

#include "moc_thurnevents.cpp"
