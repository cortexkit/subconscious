import { Provider } from '@/components/provider';
import localFont from 'next/font/local';
import './global.css';

// Served from this site, like everything else. The licence is beside the file.
const host = localFont({ src: './host-grotesk.woff2', weight: '300 800', display: 'block', variable: '--font-host' });

export default function Layout({ children }: LayoutProps<'/'>) {
  return (
    <html lang="en" className={host.variable} suppressHydrationWarning>
      <body className="look-ground flex min-h-screen flex-col">
        <Provider>{children}</Provider>
      </body>
    </html>
  );
}
