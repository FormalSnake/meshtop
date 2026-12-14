/// ScreenCaptureKit can apply only one configuration at a time, including the initial start.
public struct CaptureSize {
  public struct Size: Equatable {
    public let width: Int
    public let height: Int
  }

  private var wanted: Size
  private var submitted: Size
  private var busy = true

  public init(width: Int, height: Int) {
    wanted = Size(width: width, height: height)
    submitted = wanted
  }

  public mutating func resize(width: Int, height: Int) -> Size? {
    wanted = Size(width: width, height: height)
    return next()
  }

  public mutating func completed() -> Size? {
    busy = false
    return next()
  }

  private mutating func next() -> Size? {
    guard !busy, wanted != submitted else { return nil }
    busy = true
    submitted = wanted
    return submitted
  }
}
