package axon.log @1;

enum Level { Trace, Debug, Info, Warn, Error }
struct Record { level: Level, target: string, message: string, fields: map<string, string> }

protocol Sink {
    @effect(write) write(record: Record);
}
