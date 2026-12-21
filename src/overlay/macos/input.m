#import <AppKit/AppKit.h>
#import <objc/message.h>
#include <stdbool.h>

// All calls (including asynchronous input-method callbacks) run on the main
// thread. The receiver copies the bytes and updates the document synchronously.
enum { DDMark = 1, DDInsert, DDUnmark, DDCancel, DDDelete, DDEnter };
typedef void (*DDInput)(const void *, NSWindow *, unsigned, const char *, NSUInteger, NSRange, NSRange);
static const NSRange unspecified = {NSNotFound, 0};

@interface DeskDiveInputView : NSView <NSTextInputClient> {
@public
    const void *context;
    DDInput send;
    BOOL active;
    NSString *document;
    NSRange marked, selection;
    NSRect candidate;
    BOOL handlingKey, consumed;
}
@end

@implementation DeskDiveInputView
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)hasMarkedText { return marked.length != 0; }
- (NSRange)markedRange { return marked; }
- (NSRange)selectedRange { return selection; }
- (NSArray<NSAttributedStringKey> *)validAttributesForMarkedText { return @[]; }
- (NSInteger)windowLevel { return self.window.level; }

- (void)emit:(unsigned)kind text:(id)value selected:(NSRange)range replacing:(NSRange)replacement {
    if (!active || !send) return;
    NSString *text = [value isKindOfClass:NSAttributedString.class] ? [value string] : value;
    const char *bytes = text.UTF8String;
    if (!bytes) return;
    if (handlingKey) consumed = YES;
    send(context, self.window, kind, bytes, [text lengthOfBytesUsingEncoding:NSUTF8StringEncoding],
         range, replacement);
}

- (void)setMarkedText:(id)value selectedRange:(NSRange)range replacementRange:(NSRange)replacement {
    [self emit:DDMark text:value selected:range replacing:replacement];
}

- (void)insertText:(id)value replacementRange:(NSRange)range {
    [self emit:DDInsert text:value selected:unspecified replacing:range];
}

- (void)unmarkText {
    if (self.hasMarkedText) [self emit:DDUnmark text:@"" selected:unspecified replacing:unspecified];
}

- (void)cancelOperation:(id)sender {
    BOOL composing = self.hasMarkedText;
    [self emit:DDCancel text:@"" selected:unspecified replacing:unspecified];
    if (composing) [self.inputContext discardMarkedText];
}

- (void)keyDown:(NSEvent *)event {
    if (!active) return;
    // Escape discards instead of accepting via unmarkText. The physical
    // interruption monitor receives the Quartz event independently.
    if (event.keyCode == 53 && self.hasMarkedText) {
        [self cancelOperation:self];
        return;
    }
    handlingKey = YES;
    consumed = self.hasMarkedText;
    [self interpretKeyEvents:@[event]];
    handlingKey = NO;
}

- (void)doCommandBySelector:(SEL)command {
    if (!active || (handlingKey && consumed)) return;
    if (command == @selector(cancelOperation:)) {
        [self cancelOperation:self];
    } else if (command == @selector(deleteBackward:)) {
        [self emit:DDDelete text:@"" selected:unspecified replacing:unspecified];
    } else if (command == @selector(insertNewline:)) {
        [self emit:DDEnter text:@"" selected:unspecified replacing:unspecified];
    } else {
        [super doCommandBySelector:command];
    }
}

- (NSAttributedString *)attributedSubstringForProposedRange:(NSRange)range
                                                actualRange:(NSRangePointer)actual {
    if (actual) *actual = unspecified;
    if (range.location > document.length || range.length > document.length - range.location)
        return nil;
    NSUInteger end = NSMaxRange(range);
    if ((range.location < document.length && CFStringIsSurrogateLowCharacter([document characterAtIndex:range.location])) ||
        (end < document.length && CFStringIsSurrogateLowCharacter([document characterAtIndex:end])))
        return nil;
    if (actual) *actual = range;
    return [[NSAttributedString alloc] initWithString:[document substringWithRange:range]];
}

- (NSRect)firstRectForCharacterRange:(NSRange)range actualRange:(NSRangePointer)actual {
    // The single-line HUD reports its visible selection, or its insertion
    // edge for a caret query. Window coordinates are already in points.
    NSRect local = candidate;
    NSRange covered = selection;
    if (!range.length) {
        local.origin.x += local.size.width;
        local.size.width = 0;
        covered = NSMakeRange(NSMaxRange(selection), 0);
    }
    if (actual) *actual = covered;
    NSWindow *window = self.window;
    if (!window || !active) return NSZeroRect;
    SEL convert = @selector(convertRectToScreen:);
#if defined(__x86_64__)
    NSRect result;
    ((void (*)(NSRect *, id, SEL, NSRect))objc_msgSend_stret)(&result, window, convert, local);
    return result;
#else
    return ((NSRect (*)(id, SEL, NSRect))objc_msgSend)(window, convert, local);
#endif
}

- (NSUInteger)characterIndexForPoint:(NSPoint)point {
    NSRect box = [self firstRectForCharacterRange:selection actualRange:NULL];
    return NSPointInRect(point, NSInsetRect(box, -1, 0)) ? selection.location : NSNotFound;
}
@end

void deskdive_input_install(NSWindow *window, const void *context, DDInput send) {
    DeskDiveInputView *view = [[DeskDiveInputView alloc] initWithFrame:window.contentView.bounds];
    view->context = context;
    view->send = send;
    view->document = @"";
    view->marked = unspecified;
    window.contentView = view;
}

void deskdive_input_sync(NSWindow *window, const char *bytes, NSUInteger length,
                         NSRange marked, NSRange selection) {
    DeskDiveInputView *view = (DeskDiveInputView *)window.contentView;
    view->document = [[NSString alloc] initWithBytes:bytes length:length encoding:NSUTF8StringEncoding];
    view->marked = marked;
    view->selection = selection;
}

void deskdive_input_anchor(NSWindow *window, NSRect local) {
    DeskDiveInputView *view = (DeskDiveInputView *)window.contentView;
    view->candidate = local;
    if (view->active) [view.inputContext invalidateCharacterCoordinates];
}

bool deskdive_input_focus(NSWindow *window, bool editing, bool discard) {
    DeskDiveInputView *view = (DeskDiveInputView *)window.contentView;
    view->active = editing;
    if (!editing && discard) {
        view->document = @"";
        view->marked = unspecified;
        view->selection = NSMakeRange(0, 0);
        [view.inputContext discardMarkedText];
    }
    if (![window makeFirstResponder:editing ? view : nil]) return false;
    if (editing) [view.inputContext invalidateCharacterCoordinates];
    return true;
}
